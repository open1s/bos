# Agent Request View: contribution snapshot consistency

Status: Proposed  
Related: #476, #477, #478, #479, #480

## 1. Decision

Ferris-managed contributions exposed through Agent must be read through one immutable, request-pinned view. Do not coordinate the current independently mutable registries by acquiring several locks and do not hold registry locks while invoking extension code.

The design has two levels:

- `AgentContributionSnapshot`: immutable, versioned catalog projection for Agent-facing contributions.
- `AgentRequestView`: a per-request lease that pins one snapshot and supplies all Agent-facing reads and dispatch resolution for that request.

The Ferris Contribution Catalog remains the authority. The Agent snapshot is a runtime projection, not a second package or lifecycle manager.

## 2. Source findings

The current `crates/agent/src/agent/agentic/mod.rs` has distinct mutable contribution stores:

- `live_tools: Arc<RwLock<ToolRegistry>>`
- `live_prompts: Arc<RwLock<Vec<String>>>`
- `conditional_prompts: Arc<RwLock<Vec<ConditionalPrompt>>>`
- `live_skills: Arc<RwLock<Vec<SkillContent>>>`

Read paths access these independently. For example, `all_tools` reads the base registry and live tool overlay; `all_skills` separately reads live skills; conditional prompt selection has its own snapshot method. There is no common revision carried across those reads.

The Agent clone implementation shares the live overlay Arcs. Its `plugins` field is `agent::agent::plugin::PluginRegistry`, an ordered LLM/tool/stream hook registry whose clone shares an internal `Arc<Mutex<Vec<Arc<dyn AgentPlugin>>>>`; it is not the BSH extension-contribution registry.

The BSH extension-contribution registry is `agent::plugins::PluginRegistry`, a separate host-owned value passed alongside `Agent` to extension installation. It stores synchronous plugin tools, panels, commands and an owner map. In the current Ferris adapter, extension tools are installed into `Agent::live_tools` as `AsyncTool` wrappers, while commands and panels go into this separate registry. The `ContributionLease` removes these Agent overlays and registry items through distinct operations. Those operations do not form one publication transaction.

`HostContributionSink::apply` calls `install_with_lease`, which mutates the Agent and PluginRegistry while processing contributions. Some conflicts are logged and skipped. This is incompatible with failure-atomic preparation.

## 3. Snapshot shape

Illustrative types (not a final public API):

```rust
struct AgentContributionSnapshot {
    revision: CatalogRevision,
    generations: Arc<[GenerationContributionView]>,
    tools: ImmutableToolView,
    prompts: Arc<[ConditionalPrompt]>,
    skills: Arc<[SkillContent]>,
    commands: Arc<[CommandDescriptor]>,
    panels: Arc<[PanelDescriptor]>,
}

struct AgentRequestView {
    snapshot: Arc<AgentContributionSnapshot>,
    // Base/static Agent state may be referenced separately.
}
```

Each executable tool entry must carry a generation-scoped dispatch handle, not only an `Arc<dyn AsyncTool>` that is removed from a mutable name registry. The dispatch handle identifies the owning Generation and participates in admission/drain accounting.

The snapshot may be backed by `Arc<RwLock<Arc<Snapshot>>>` or an equivalent short critical-section publication primitive. Do not add a new dependency solely to obtain an atomic pointer swap before measuring the current synchronization model. The invariant is immutable readers plus one publication point.

## 4. Request boundary

The request boundary is the point at which BSH begins assembling one logical Agent request/turn, before it reads any Ferris-managed prompt, skill or tool contribution.

At that point:

1. Acquire one `AgentRequestView` from the current catalog projection.
2. Resolve conditional prompts and context contributions from that view.
3. Resolve skills and skill instructions from that view.
4. Build the model-visible tool schemas from that view.
5. Carry the same view/revision into tool dispatch for every tool call belonging to that logical request.
6. Release the request lease when the logical request is complete; each dispatched call may hold a narrower in-flight generation lease if it outlives the request.

A request must not call `Agent::all_tools()` and later independently call `Agent::all_skills()` / `conditional_prompts()` against a newly published state. Those legacy convenience methods can remain for compatibility, but the Ferris-managed execution path must use the request view.

If one user turn contains multiple provider round-trips and tool-call iterations, the contract must explicitly define whether the catalog view is pinned for the entire turn or per provider request. Default: pin for the entire logical turn so a tool schema advertised earlier in the turn remains dispatchable by the matching generation. Security revocation is the explicit exception and may invalidate the pinned dispatch handle.

## 4.1 BSH execution-path audit

The current shared BSH turn path confirms that the default scope must be the entire logical BSH turn, not an individual provider request:

1. Both the desktop Runner and Host AgentExecutor call `runtime::turn_core::run_turn`. The Host executor's adapter does not own a separate Agent execution loop.
2. After optional auto-compaction and action-intent installation, `run_turn` calls `runtime::context_prepare::prepare`.
3. `context_prepare::prepare` currently reads Ferris-facing state through several independent paths: `agent.assemble_prompt(input)`, `agent.capability_tool_names()`, `agent.conditional_prompts()`, and `agent.all_tools()`. The prompt assembly also reaches Agent's live prompt and model-tool preparation paths.
4. `run_turn` then calls `agent.stream(input)`. One `Agent::stream` drives `ReActEngine::react_stream`, whose loop may perform multiple provider requests and tool-call iterations before yielding its terminal token.
5. `Agent::stream` obtains or builds a ReAct engine, refreshes the model-visible tool array for the current turn, assembles the prompt again, and then runs the engine. The engine is cached after the stream for reuse by a later turn.

This makes `run_turn`, after intent has been set and before `context_prepare::prepare`, the correct BSH acquisition boundary. The view must remain alive through the complete `Agent::stream` and all of its provider/tool iterations. A per-provider-request pin is insufficient: a tool advertised in an earlier iteration must still dispatch to the same generation in a later iteration of that logical turn.

The audit also found a concrete consistency hazard in the current Agent execution path:

- `Agent::stream` refreshes `context.tools` for the current turn, but a cached `ReActEngine` may retain tool adapters constructed earlier by `build_react_engine`. Those adapters materialize base/live tool registrations; they are not automatically the same immutable view as the newly refreshed provider tool array. The Agent hook `PluginRegistry` is separate and is not the BSH `agent::plugins::PluginRegistry` used for command/panel contributions.
- The `load_skill` tool closure and skill-discovery tool capture the shared `live_skills` Arc and read it when invoked. Without a request-bound resolver, a skill lookup later in a turn can observe a newer live overlay than the one used to assemble that turn's prompt/context.
- Prompt/context preparation and Agent stream assembly currently perform separate reads. For example, conditional prompts are selected in `context_prepare::prepare`, while Agent prompt assembly and tool preparation occur again in `Agent::stream`.

Therefore, implementation must not stop at adding a snapshot parameter to `context_prepare::prepare`. The same `AgentRequestView` must reach the Agent stream/engine construction path and every Ferris-managed dispatch or skill resolver. Either construct request-bound adapters from the pinned view for each stream, or use a proven revision-aware engine strategy that cannot dispatch against a different generation. Any engine cache retained across turns must not silently retain a previous generation's adapters or BSH command/panel projection.

Relevant source paths:

- `crates/bsh/src/runtime/turn_core.rs`: `run_turn` and the shared logical turn loop.
- `crates/bsh/src/runtime/context_prepare.rs`: prompt/context, conditional-prompt and tool-identity reads.
- `crates/bsh/src/runner.rs`: desktop Runner adapter into `run_turn`.
- `crates/bsh/src/runtime/agent_exec.rs`: Host AgentExecutor adapter into `run_turn`.
- `crates/agent/src/agent/agentic/engine.rs`: `build_react_engine`, `Agent::stream`, cached engine/context, tool adapters and live skill closures.

## 4.2 Proposed internal API seams

This is an implementation contract, not a commitment to public Rust type names or a final generic API.

### Ownership model

Keep three layers distinct:

- **Catalog publication:** one immutable AgentContributionSnapshot and its revision.
- **Logical request pin:** one AgentRequestView shared by all work in one run_turn.
- **Per-dispatch execution:** a short-lived generation call lease acquired through the pinned request view.

Illustrative shape:

```rust
struct AgentContributionSnapshot {
    revision: CatalogRevision,
    tools: Arc<[ToolContributionView]>,
    prompt_fragments: Arc<[PromptContributionView]>,
    conditional_prompts: Arc<[ConditionalPromptView]>,
    skills: Arc<[SkillContributionView]>,
    plugin_projection: Arc<PluginProjection>,
}

struct AgentRequestView {
    snapshot: Arc<AgentContributionSnapshot>,
    generation_pins: Arc<RequestGenerationPins>,
}

impl AgentRequestView {
    fn revision(&self) -> CatalogRevision;
    fn tools(&self) -> &[ToolContributionView];
    fn skills(&self) -> &[SkillContributionView];
    fn conditional_prompts(&self) -> &[ConditionalPromptView];
    fn resolve_tool(&self, public_id: &ToolId) -> Result<DispatchLease, DispatchError>;
}
```

The snapshot separates immutable descriptors/schema from executable dispatch handles. It must not serialize or clone extension runtime state as if it were plain manifest data. Runtime handles identify the exact generation and are only invoked after all catalog synchronization has been released.

### Safe pin acquisition

Loading an Arc<Snapshot> and incrementing generation pins as two unrelated operations is not safe: commit/retirement could close an old generation between those operations.

The catalog publication owner must provide one short, synchronous pin operation that:

1. reads the currently published snapshot;
2. establishes request pins for the generations represented by that snapshot while their request admission is still open; and
3. returns the immutable snapshot plus the acquired pin set.

Commit/retirement must coordinate with that operation so a request sees either the old snapshot with valid old-generation pins or the new snapshot with valid new-generation pins—never a snapshot whose generations have already become undispatchable. No extension callback, await, IPC or process operation occurs inside this critical section.

A request pin preserves the right of an already-started logical turn to dispatch against its snapshot after a newer revision commits. A dispatch lease then accounts for the actual invocation and is released on completion, cancellation or drop. Security revocation may invalidate both rights explicitly.

### BSH and Agent plumbing

The intended internal call shape is:

```rust
// run_turn: after compaction/cancellation checks and action-intent install
let request_view = agent.begin_request_view()?;

let injections = context_prepare::prepare(
    agent,
    &request_view,
    &input,
    /* existing turn context */
).await;

let stream = agent.stream_with_view(input, request_view.clone());
```

The exact signatures can differ, but the view must be an explicit parameter—not hidden in a task-local/global slot. The same view must be used by:

- context preparation and conditional-prompt activation;
- Agent prompt assembly, including live prompt fragments;
- model tool schema construction/admission and provider request description;
- skill discovery, lookup, dependency composition and instruction loading;
- PluginRegistry/plugin projection used by the request;
- tool dispatch and generation-scoped call leases.

The view remains alive until the stream reaches a terminal state or is dropped. The AgentRequestView clone shares one logical request lease; it must not create an unrelated request admission each time it is cloned.

### ReAct engine cache boundary

The current engine cache stores an engine built with concrete tool adapters and a by-value PluginRegistry clone. A per-turn request view cannot simply be added to context preparation while leaving this cache untouched.

Two viable implementation shapes should be measured:

1. Build Ferris-facing adapters per logical turn from the pinned view, while caching only engine state that is independent of Ferris generation membership; or
2. Keep a reusable engine with a stable request-aware dispatcher whose active request view is explicitly supplied for each stream and is captured by each tool invocation.

Do not choose between these based only on intuition. The acceptance requirement is stronger than either implementation: provider-visible schemas, skill resolution, plugin projection and actual dispatch must all resolve through the same revision. A cache hit must never reuse a prior turn's concrete Ferris adapter or PluginRegistry snapshot by accident.

### Static and legacy registrations

The base Agent registry and host-owned legacy registrations remain a separate static/host layer. A request view combines that layer with the Ferris snapshot through a deterministic precedence and collision-validation rule. Legacy APIs must not mutate the Ferris snapshot directly. If a legacy registration needs dynamic retirement, represent it as an explicit host-owned generation rather than assigning it a fake Ferris package owner.
## 4.3 Snapshot and projection ownership

Story 2 should add the Agent-facing immutable value and its read-only projection seam without changing how `Agent::stream` currently executes. The source audit supports placing the Agent-specific types in the Agent crate, while keeping the publication root and Ferris integration in BSH.

### Agent-facing value

Illustrative internal shape:

```rust
pub struct AgentContributionRevision(u64);

pub struct AgentContributionSnapshot {
    revision: AgentContributionRevision,
    tools: Arc<[AgentToolContribution]>,
    prompt_fragments: Arc<[String]>,
    conditional_prompts: Arc<[ConditionalPrompt]>,
    skills: Arc<[SkillContent]>,
}

pub struct AgentToolContribution {
    name: Arc<str>,
    description: Arc<str>,
    schema: Arc<serde_json::Value>,
    dispatch: Arc<dyn AsyncTool + Send + Sync>,
}
```

This is an Agent-facing projection, not a copy of the Ferris manifest/catalog model. The BSH adapter builds it from one validated Ferris catalog revision. The Agent crate uses the host-neutral `AgentContributionRevision(u64)` token rather than importing a Ferris Core revision type; BSH maps its authoritative catalog revision into this identity. The Agent crate never allocates or advances the revision. Preserve the catalog's deterministic contribution order; do not reorder prompt fragments or skills unless their existing semantics explicitly permit it. The tool name, description, schema and dispatch adapter must be produced from the same contribution descriptor.

Ferris-managed BSH tools currently enter Agent as `AsyncTool` wrappers. The snapshot's dispatch field must therefore contain a host-created generation-aware adapter, not a raw `Runtime` handle. That adapter is responsible for policy admission and acquiring/releasing the exact generation's in-flight call lease. It must not be possible to retrieve a raw runtime from the snapshot and invoke it outside that path.

The snapshot must not contain `agent::agent::plugin::PluginRegistry`: that registry is the Agent hook chain, not the extension-contribution catalog. The BSH `agent::plugins::PluginRegistry` currently owns command/panel descriptors (and supports legacy synchronous plugin tools); it belongs in the BSH host projection, not in the Agent hook registry.

### Projection handle

Agent clones need a shared read-only handle, but that handle must not introduce a second publication pointer. The handle is a façade over the BSH-owned publication authority, not an independently mutable `Arc<RwLock<Arc<AgentContributionSnapshot>>>` owned by Agent.

Illustrative contract:

```rust
pub trait AgentContributionSource: Send + Sync {
    fn current_snapshot(&self) -> Arc<AgentContributionSnapshot>;
}

#[derive(Clone)]
pub struct AgentContributionProjection {
    source: Arc<dyn AgentContributionSource>,
}
```

The BSH implementation resolves `current_snapshot()` from the same published catalog root that owns the Ferris contribution revision. A cache of the Agent projection is allowed only as a derived cache keyed by the catalog revision; it is not a publication authority and must never be independently advanced.

Story 2 attaches this projection handle to Agent and clones it with the Agent; the handle's internal source remains shared across Agent clones. Existing `all_tools`, `all_skills`, prompt assembly and `stream()` continue using their current paths until Story 3/4 explicitly switches them. Do not dual-read both the projection and live overlays in one execution path during Story 2.

### Publication root and UI projection

The BSH host publication owner must publish one immutable root that associates:

- the committed Ferris catalog snapshot and catalog revision;
- the Agent-facing snapshot for that exact revision; and
- the BSH command/panel projection for that exact revision.

Readers must acquire these from one root/revision. Do not update the Ferris catalog pointer, Agent projection pointer and PluginRegistry maps sequentially and describe the sequence as atomic. If the existing Ferris manager cannot publish a host projection with the catalog in one operation, introduce a narrow host publication port and make it the single commit linearization point; the manager must not expose a second independently readable active revision.

The existing mutable `agent::plugins::PluginRegistry` can remain as a compatibility facade for non-Ferris callers during migration. Ferris-managed command/panel discovery must read the immutable projection. Any mutable registry view used by existing UI code is rebuilt or reconciled from the committed revision and reports the revision it represents; it does not become the source for Agent dispatch.

### What the snapshot is not

- It is not a runtime process or Host Pool member; runtime process lifetime remains separate.
- It is not a generation admission token. An `Arc<AgentContributionSnapshot>` alone does not authorize a request to enter a retired generation.
- It is not a request lease. Story 3 must acquire the catalog revision and generation request pins together, then carry that lease with the `AgentRequestView`.
- It is not the Agent hook registry and does not silently change hook registration semantics.
- It is not a serialization format. Runtime handles and trait objects remain in-memory host-owned objects.

### Story 2 acceptance

- Snapshot contents are immutable after construction and expose no mutation methods.
- The snapshot revision is supplied by the catalog publication owner; Agent must not maintain a competing revision counter.
- Every Ferris-managed tool entry pairs its model-visible descriptor with a generation-aware dispatch adapter from the same contribution.
- Agent clones share the same read-only projection source; cloning does not deep-copy or independently publish the projection.
- The BSH publication root associates Ferris, Agent and command/panel projections with one revision.
- No existing execution path is switched in this story; the current live overlay behavior remains unchanged.
- Unit tests cover deterministic projection, duplicate rejection before publication, clone handle identity/visibility, and no mutation through the public projection API.
## 4.4 Request pin acquisition contract

The snapshot projection added in Story 2 is not sufficient to start a logical request. `current_snapshot()` can return an immutable snapshot after its represented generations have stopped admitting new work. Request execution must acquire the snapshot and its generation request pins as one host-owned operation.

### Agent-facing contract

The Agent crate should expose a request view that keeps both the immutable snapshot and an opaque host-owned lease alive:

```rust
pub trait AgentRequestLease: Send + Sync {}

pub struct AgentRequestView {
    snapshot: Arc<AgentContributionSnapshot>,
    lease: Arc<dyn AgentRequestLease>,
}

impl AgentRequestView {
    pub fn snapshot(&self) -> &Arc<AgentContributionSnapshot>;
}

pub trait AgentContributionSource: Send + Sync {
    fn current_snapshot(&self) -> Arc<AgentContributionSnapshot>;

    fn acquire_request_view(
        &self,
    ) -> Result<AgentRequestView, AgentRequestViewError>;
}
```

The exact error shape may be refined during implementation, but acquisition must fail explicitly when the host cannot pin every generation represented by the current snapshot. It must never silently return an unpinned snapshot.

The host creates the `AgentRequestView` only after acquiring all required request pins. The lease is opaque to Agent; it exists to keep those pins alive until the last clone of the logical request view is dropped. Cloning an `AgentRequestView` clones the same `Arc` lease and does not create a second logical request admission.

`AgentContributionProjection::begin_request_view()` delegates to the source. `Agent::begin_request_view()` delegates to its attached projection and returns no view only for Agents that have no Ferris contribution source. Request execution must not use `current_snapshot()` as a substitute for this operation.

### Host publication linearization

The BSH publication owner must implement acquisition against the same root used for commit:

1. Enter the short publication synchronization region.
2. Read the current immutable publication root and its Agent snapshot.
3. For every distinct GenerationId represented by that snapshot, atomically acquire a request pin while admission is open.
4. If any pin fails, release the pins already acquired and return an explicit acquisition error (or retry against a newer root under a bounded policy).
5. Return the snapshot and one composite request lease.
6. Leave the synchronization region before prompt assembly, extension callbacks, tool execution, IPC or any await.

Commit/retirement must coordinate with this operation. A request racing a commit must receive either the old root with valid pins for all of its generations or the new root with valid pins for all of its generations. It must never receive an old snapshot whose generations have already closed request admission.

This is the request-side counterpart of the single publication linearization point in the Contribution Catalog RFC. A separately loaded snapshot Arc followed by later pin attempts is not equivalent.

### Logical-turn integration

The BSH call sequence is:

```rust
// After optional compaction, cancellation checks and action-intent install.
let request_view = agent.begin_request_view()?;

let injections = context_prepare::prepare(
    agent,
    request_view.as_ref(),
    &input,
    /* existing turn context */
).await;

let stream = agent.stream_with_view(input, request_view);
```

The exact signatures may differ. The view must be acquired once in `run_turn`, before `context_prepare::prepare`, and remain alive through the terminal state or drop of the entire Agent stream. Desktop Runner and Host AgentExecutor already share this `run_turn` boundary.

The same view must govern conditional prompt activation, Agent prompt fragments, tool schema construction, skill discovery/loading, and the adapters used by every provider/tool iteration. A per-provider-request acquisition is too late and breaks the guarantee that a tool advertised earlier in the same turn remains routable.

### Request pins versus call leases

The request lease and per-dispatch call lease serve different purposes:

- The request lease prevents normal retirement from destroying a generation that an already-started logical turn may still need.
- A call lease accounts for one actual tool invocation and is released when that invocation completes, is cancelled, or is dropped.
- A request lease does not bypass policy admission and does not itself authorize a tool call.
- Explicit security revocation may invalidate request pins and cancel in-flight calls according to the security policy.
- Retiring one generation must not terminate a shared runtime process while other generations still use it.

The snapshot's dispatch adapter remains bound to the exact GenerationId. It acquires the generation's call lease before invoking the runtime and releases catalog synchronization before doing so.

### Safe rollout boundary

Do not switch model-visible tool schemas to the new snapshot while the ReAct engine still dispatches through adapters materialized from the mutable live overlay. That would advertise one revision and execute another.

The implementation may add the request-view acquisition API and host pin machinery independently, but the execution cutover must switch prompt/skill/tool discovery and request-bound dispatch as one coherent behavior change. The existing engine cache must either be bypassed for request-bound Ferris adapters or redesigned so it cannot retain adapters from a previous revision. No task-local or process-global mutable "current request" slot is acceptable.

Story 3 depends on the Contribution Catalog implementation in #478: generation identity/read-pin support, atomic publication and the BSH host projection must exist before `run_turn` can acquire a valid view. The Agent API alone cannot supply the missing generation admission guarantee.

## 5. Publication and compatibility

Ferris prepares a complete candidate snapshot without mutating live Agent registries. It validates all namespaces and host projections, then commits the candidate through the Contribution Catalog's single publication point.

The Agent projection must be updated as part of the same logical commit. If Ferris and Agent live in the same process, this should be one shared catalog object or one owner-controlled publication operation, not two independently visible pointer swaps. If a UI projection must update asynchronously, it consumes the committed revision and reports lag; it is not the authority for Agent dispatch.

Existing non-Ferris APIs (`add_live_async_tool`, prompt/skill registration, and `agent::plugins::PluginRegistry` methods) require a compatibility strategy. The Agent hook registry (`agent::agent::plugin::PluginRegistry`) is a distinct extension point and is outside the Ferris contribution projection unless a separate hook-contribution contract is explicitly added:

- keep static/base registrations separate from Ferris-managed generations; or
- adapt them into an explicit host-owned generation with stable identity.

Do not let legacy calls mutate the Ferris-managed snapshot behind the catalog's back. Deprecation is not required in the first migration slice.

## 6. Clone and registry ownership semantics

The current `Agent::clone()` shares the live overlay Arcs (`live_tools`, `live_prompts`, `conditional_prompts`, `live_skills`) and the Agent hook registry's internal Arc-backed list. It does not clone the BSH `agent::plugins::PluginRegistry`, because that registry is not an Agent field: BSH owns and passes it separately to extension installation.

The future request-view design must therefore:

- Give participating Agent clones a shared read-only projection handle to the same published contribution state.
- Give each logical turn its own `AgentRequestView` lease, pinned from that shared publication authority.
- Keep base/static Agent configuration semantics unchanged.
- Keep Agent hook plugins distinct from Ferris package contributions; do not silently fold hook registration into the Ferris catalog.
- Project BSH command/panel descriptors from the same committed catalog revision as Agent tools/prompts/skills. The mutable `agent::plugins::PluginRegistry` must become a compatibility projection/consumer, not a second Ferris publication authority.

Do not silently change all Agent clone semantics. Introduce the shared projection narrowly and preserve existing behavior for non-Ferris state.

## 7. Dispatch and drain

Tool dispatch follows this sequence:

1. Resolve the public tool ID from the request-pinned snapshot.
2. Verify the exact GenerationId and policy admission.
3. Acquire an in-flight lease for that generation.
4. Release snapshot/catalog synchronization.
5. Invoke the runtime.
6. Release the in-flight lease on completion, cancellation or drop.

Commit prevents new requests from acquiring the old snapshot. Requests already pinned may continue using it. Generation retirement closes new dispatch admission after commit and waits for bounded drain. Force cancellation is reserved for policy/security revocation or configured shutdown deadlines.

A runtime process shared by multiple generation handles is not terminated when one generation retires.

## 8. Locking and async rules

- Never hold the snapshot publication lock across extension callbacks, tool execution, IPC, process I/O, GUI work or async cleanup.
- Build and validate candidate snapshots outside the publication critical section.
- Publication performs only revision validation and an immutable pointer/state replacement.
- Readers clone the snapshot Arc under a short read lock and then operate without holding the lock.
- In-flight counters use generation-scoped synchronization independent of the catalog lock.
- Do not implement atomicity by taking live_tools, live_prompts, conditional_prompts, live_skills and PluginRegistry locks in sequence.

## 9. Migration slices

Each story is at most three working days:

1. **Request boundary audit and API design (2d):** completed by the source trace in §4.1. The boundary is `run_turn`, after intent installation and before `context_prepare::prepare`; the lease spans the full `Agent::stream` ReAct loop, including every provider/tool iteration. The implementation must also resolve the cached-engine adapter mismatch described there.
2. **Snapshot types and projection adapter (3d):** add immutable Agent-facing snapshot and a shared projection handle without changing the existing execution path.
3. **Request pinning (3d):** acquire one view at turn/request start and route prompt, skills and tool schema reads through it.
4. **Pinned dispatch and generation admission (3d):** dispatch tools through the same view and generation-scoped in-flight lease.
5. **Compatibility adapters (3d):** route legacy live registration APIs through a host-owned/static layer or explicit compatibility generation.
6. **Consistency tests (2d):** verify one revision across prompt/skills/tool discovery/dispatch and clone behavior under concurrent publication.

## 10. Acceptance criteria

- A BSH logical turn observes one catalog revision for all Ferris-managed prompt, skill, tool schema and dispatch operations, including every provider/tool iteration inside `Agent::stream`.
- A tool advertised from generation N remains routable to N for an already-pinned request after N+1 commits, unless security revocation explicitly invalidates it.
- New requests after commit observe only N+1.
- No async extension code runs while a catalog/snapshot lock is held.
- A failed candidate prepare leaves the published snapshot unchanged.
- Agent clones participating in one host share publication visibility but have independent request leases.
- The BSH `agent::plugins::PluginRegistry` cannot independently publish Ferris-managed contribution changes; the Agent hook registry remains a separate concern.
- Legacy non-Ferris registrations remain functional and have explicit ownership semantics.
- Tests exercise concurrent commit during request assembly, multiple provider/tool iterations, cached-engine reuse across turns, stale dispatch, skill lookup, clone visibility and forced security revocation.

## 11. Non-goals

- Replacing Agent's entire internal architecture.
- Introducing a global Agent lock.
- Requiring every Agent caller outside Ferris/BSH to adopt the request view immediately.
- Selecting a lock-free/atomic pointer crate without performance evidence.
- Implementing the VS Code Extension Host in this slice.


## 6. Implementation mapping

The host-neutral Agent API now exposes `AgentRequestView`: an immutable `AgentContributionSnapshot` paired with an opaque `AgentRequestLease`. Cloning a view shares the same lease. Existing projection sources remain source-compatible through a default `acquire_request_view` implementation that fails closed; a host must explicitly implement atomic generation pinning before BSH can use the request-view execution path.

BSH's `PublishedContributionRoot` implements request acquisition by taking the root read lock, cloning that exact root revision, and acquiring a request lease for every generation represented by it before releasing the lock. The resulting `ContributionRequestView` is carried as the opaque Agent lease. When its final owner drops, it releases the generation leases and immediately retries the retired-generation queue.

The shared BSH `run_turn` path acquires the view after optional auto-compaction and action-intent installation, before context preparation. It retains the original view through context assembly, provider iterations, ReAct tool dispatch, stream completion/cancellation and observer completion. At this boundary the Agent also freezes its legacy live tool, skill, prompt and conditional-prompt overlays; these remain a separate compatibility layer, while Ferris contributions come only from the immutable root snapshot.

The request stream builds a fresh ReActEngine for the pinned view and never takes or populates the cross-turn engine/context cache. The request-scoped tool registry, deferred-tool discovery, skill search/load adapters, model tool schemas, prompt fragments and conditional prompts are all derived from the same request view. The prompt assembly cache key includes both the contribution revision and a unique request-view identity, preventing concurrent turns at the same catalog revision from reusing one another's legacy overlay or prompt assembly.

This closes the stale cached-adapter path: an engine built for an earlier Ferris revision is not reused for a pinned turn. `Agent::stream` automatically acquires a request view when a host projection is attached; callers without a projection retain the legacy unpinned path. BSH `run_turn` passes its already-acquired view into `stream_with_view`, avoiding a second acquisition and keeping context preparation and execution on the same revision. Tests cover source fail-closed behavior, lease lifetime across view clones, frozen legacy tool visibility, request-view tool advertisement, fresh request engine construction, and root generation finalization when the final request view drops.

## 7. Validation boundary

The implementation is staged as a Draft PR. Rust tests, formatting and Clippy must run in CI before merge. The next integration checks should cover both BSH AgentExecutor and GUI Runner entry paths through `run_turn`, provider errors, cancellation, tool errors, and retirement racing with a request that already owns a pinned view.
