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

The Agent clone implementation shares the live overlay Arcs, but clones `plugins: self.plugins.clone()` by value. Therefore, cloned Agents share some dynamic state but not a unified contribution snapshot or a shared PluginRegistry authority.

`PluginRegistry` separately owns tools, panels, commands and an owner map. Its current `remove_owner(owner)` revokes by owner string. BSH's `ContributionLease` removes tools, prompts, skills and PluginRegistry items through distinct operations. Those operations do not form one publication transaction.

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

## 5. Publication and compatibility

Ferris prepares a complete candidate snapshot without mutating live Agent registries. It validates all namespaces and host projections, then commits the candidate through the Contribution Catalog's single publication point.

The Agent projection must be updated as part of the same logical commit. If Ferris and Agent live in the same process, this should be one shared catalog object or one owner-controlled publication operation, not two independently visible pointer swaps. If a UI projection must update asynchronously, it consumes the committed revision and reports lag; it is not the authority for Agent dispatch.

Existing non-Ferris APIs (`add_live_async_tool`, prompt/skill registration, PluginRegistry methods) require a compatibility strategy:

- keep static/base registrations separate from Ferris-managed generations; or
- adapt them into an explicit host-owned generation with stable identity.

Do not let legacy calls mutate the Ferris-managed snapshot behind the catalog's back. Deprecation is not required in the first migration slice.

## 6. Clone semantics

Agent clones must have explicit semantics:

- Clones intended to participate in the same runtime/request domain share the same catalog projection handle.
- A request clone captures its own immutable `AgentRequestView` at request start.
- Mutating a clone's base/static configuration must not mutate another clone's static configuration.
- Ferris-managed generation publication must be visible to all participating clones through the shared catalog projection.
- Plugin/UI descriptors are projected from the same revision; cloning a mutable PluginRegistry by value must not create an alternate Ferris contribution authority.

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

1. **Request boundary audit and API design (2d):** trace BSH turn construction, prompt/context assembly, skill resolution, tool schema admission and dispatch; specify exact request scope and clone ownership.
2. **Snapshot types and projection adapter (3d):** add immutable Agent-facing snapshot and a shared projection handle without changing the existing execution path.
3. **Request pinning (3d):** acquire one view at turn/request start and route prompt, skills and tool schema reads through it.
4. **Pinned dispatch and generation admission (3d):** dispatch tools through the same view and generation-scoped in-flight lease.
5. **Compatibility adapters (3d):** route legacy live registration APIs through a host-owned/static layer or explicit compatibility generation.
6. **Consistency tests (2d):** verify one revision across prompt/skills/tool discovery/dispatch and clone behavior under concurrent publication.

## 10. Acceptance criteria

- A request observes one catalog revision for all Ferris-managed prompt, skill, tool schema and dispatch operations in its defined scope.
- A tool advertised from generation N remains routable to N for an already-pinned request after N+1 commits, unless security revocation explicitly invalidates it.
- New requests after commit observe only N+1.
- No async extension code runs while a catalog/snapshot lock is held.
- A failed candidate prepare leaves the published snapshot unchanged.
- Agent clones participating in one host share publication visibility but have independent request leases.
- PluginRegistry cannot independently publish Ferris-managed contribution changes.
- Legacy non-Ferris registrations remain functional and have explicit ownership semantics.
- Tests exercise concurrent commit during request assembly, multiple tool iterations, stale dispatch, clone visibility and forced security revocation.

## 11. Non-goals

- Replacing Agent's entire internal architecture.
- Introducing a global Agent lock.
- Requiring every Agent caller outside Ferris/BSH to adopt the request view immediately.
- Selecting a lock-free/atomic pointer crate without performance evidence.
- Implementing the VS Code Extension Host in this slice.
