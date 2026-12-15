# Ferris Contribution Catalog and Atomic Publication

Status: Proposed  
Related: #476, #477

## 1. Purpose

Define the contribution publication boundary required by Ferris generation replacement. A prepared extension generation must be invisible until commit; after commit, new admissions must resolve to the new generation while already-admitted work may finish against the old generation. Cleanup from an old generation must never remove or disable a newer generation.

This document specifies the host-neutral contract and the BSH integration direction. It does not prescribe a particular lock-free crate or commit to an implementation data structure.

## 2. Source audit

The current BSH path is not stageable:

- `HostContributionSink::apply` removes a bundle from its staging map and calls `install_with_lease` directly against the live `Agent` and `PluginRegistry`.
- `install_with_lease` registers tools, commands, panels, prompts and skills incrementally. Registration failures for several contribution kinds are logged and skipped instead of failing the activation.
- `ContributionLease` uses the extension ID as its owner. An old and a replacement activation therefore share the same removal namespace.
- The current plugin registry and Agent APIs are mutated through separate operations. There is no single publication point covering tools, prompts, skills, commands and panels.
- The existing ServiceRegistry already has useful generation-aware provider replacement and retirement/drain behavior, but that mechanism is scoped to service providers and is not yet the unified contribution publication mechanism.

These observations mean that simply adding a `stage()` method around the current installer would not provide atomic replacement.

## 3. Normative invariants

1. **Prepare is invisible.** A staged generation cannot be discovered, invoked, rendered, or selected by new work.
2. **Commit has one authority switch.** All contribution kinds belonging to one generation become active through one logical publication point.
3. **Old work remains pinned.** A request admitted before commit may finish against the exact generation snapshot it acquired.
4. **New work sees the committed snapshot.** A request admitted after commit cannot newly enter the retired generation.
5. **Ownership is generation-scoped.** Every contribution and lease is owned by a unique `GenerationId`, not only by an extension ID.
6. **Stale cleanup is harmless.** Revoking generation N cannot remove generation N+1 contributions, even when their public IDs are identical.
7. **Conflict is explicit.** Duplicate/conflicting contributions fail preparation unless the namespace defines an explicit deterministic merge rule.
8. **No host lock across extension code.** Extension callbacks, process I/O, RPC, and async shutdown never run while holding catalog or host registry locks.
9. **Cleanup is observable and retryable.** Failed revocation is retained as structured pending cleanup, not silently discarded.
10. **All surfaces share one authority.** Agent tools/prompts/skills and GUI/TUI commands/panels must derive from the same committed catalog generation or from a coherent projection of it.

## 4. Identity and ownership

The catalog distinguishes:

- `ExtensionId`: stable package identity, such as `com.example.search`.
- `GenerationId`: unique activation attempt identity. It includes or references the extension identity, package digest, monotonically increasing epoch, and a random nonce or equivalent uniqueness source.
- `ContributionId`: stable public identity within a contribution namespace, such as `tool__search` or a qualified command ID.
- `ContributionOwner`: the exact `GenerationId` that created the contribution.
- `RuntimeHandle`: the execution endpoint for one generation/member.
- `RuntimeProcessId`: identity of the process that may host one or more runtime handles.

Do not use a package version as a generation identity: reinstalling the same version, retrying activation, or rolling back can create distinct generations with identical package metadata.

## 5. Catalog model

The catalog is the authoritative immutable view of published contributions.

A catalog snapshot contains:

- active generation mapping by extension instance;
- typed contribution entries grouped by namespace;
- ownership metadata and capability/policy metadata;
- stable dispatch entries for executable contributions;
- generation-scoped leases and retirement metadata.

The implementation may use an `Arc<Snapshot>` behind a short-held read/write lock, an atomic pointer/swap primitive, or an equivalent mechanism. The required property is a single linearization point for publication, not a particular crate.

Readers acquire a request-scoped snapshot lease. The lease pins the snapshot and the selected generation for the lifetime of a logical request. A tool invocation must not perform a second unpinned lookup halfway through dispatch.

### 5.1 Request consistency

At the beginning of an Agent turn or GUI command dispatch, the host obtains a `CatalogReadLease`. Tool discovery, prompt assembly, skill resolution and command lookup for that logical operation use that same catalog revision.

A request admitted before commit can continue with the old snapshot. A request admitted after commit sees the new snapshot. This avoids mixed-generation turns where prompt context comes from N while tool routing silently switches to N+1.

### 5.2 Stable dispatch indirection

Executable contributions should be represented by stable catalog entries whose dispatch target is selected from the pinned snapshot. Avoid registering both old and new tools under the same public name in a registry that rejects duplicate names.

The dispatcher:
1. resolves the public contribution ID in the request's catalog lease;
2. obtains the owning generation's runtime handle;
3. checks generation admission and policy;
4. releases catalog synchronization;
5. invokes the runtime;
6. releases the in-flight generation lease.

A normal replacement stops new admissions to the old generation only after commit. Existing admitted calls are allowed to drain according to policy. A security revocation may use a separate force-cancel path.

## 6. Prepare, validate, commit, retire

### 6.1 Prepare

Prepare performs all fallible work that can happen without mutating the active catalog:

- construct and start the candidate runtime;
- obtain and normalize contribution descriptors;
- build generation-scoped dispatch handles;
- validate schemas, IDs, capability requirements and namespace conflicts;
- construct a private candidate catalog snapshot;
- run optional health checks.

The candidate remains unreachable from public discovery and dispatch APIs.

Prepare must not write into the live Agent or PluginRegistry. Host-specific resources that cannot be staged must be represented as candidate data or prepared handles, not published side effects.

### 6.2 Validate

Validation checks the candidate against the current catalog and policy:

- duplicate public IDs and namespace collision rules;
- dependency and service contract compatibility;
- capability admission and trust policy;
- contribution size/count limits;
- host-surface support (for example, TUI cannot claim a GUI-only panel is active);
- expected active generation still matches the replacement request.

Conflict policy must be deterministic. Default behavior is reject; silent partial registration is not acceptable for a generation commit.

### 6.3 Commit

Commit receives the expected current generation and candidate snapshot. It performs a compare-and-swap or equivalent serialized update:

- verify the expected active generation;
- publish the candidate catalog snapshot;
- mark the old generation as retired for new admissions;
- record a commit receipt and catalog revision.

The catalog swap is the linearization point. No async extension callback or host I/O occurs inside it.

If the expected generation changed, commit returns a conflict. The caller must rebase/re-prepare; it must not overwrite the newer active generation.

### 6.4 Retire and drain

After commit:

- the old generation is no longer discoverable to new requests;
- requests holding an old `CatalogReadLease` may complete;
- the host waits for bounded in-flight drain;
- cancellation/termination follows the runtime's declared policy;
- old contribution handles are disposed;
- runtime handles are shut down;
- shared runtime processes remain alive while other members still reference them.

Package-generation retirement and process retirement are separate operations.

### 6.5 Abort

Abort is idempotent and applies only to an uncommitted candidate:

- close candidate admission;
- revoke candidate-only staged handles;
- shut down the candidate runtime handle;
- retain any cleanup failures in a `DisposalReport`;
- leave the active catalog and old generation untouched.

An abort after a successful commit is not a rollback. A rollback is a new generation prepared from the desired package version and committed through the same protocol.

## 7. API semantics (illustrative)

The following names describe responsibilities, not a final Rust signature:

```rust
trait ContributionCatalog {
    async fn prepare(
        &self,
        owner: GenerationId,
        contributions: Vec<ContributionDescriptor>,
    ) -> Result<PreparedCatalog, PrepareError>;

    fn read(&self) -> CatalogReadLease;

    fn commit(
        &self,
        prepared: PreparedCatalog,
        expected_active: Option<GenerationId>,
    ) -> Result<CommitReceipt, CommitConflict>;

    async fn abort(
        &self,
        prepared: PreparedCatalog,
    ) -> DisposalReport;

    async fn retire(
        &self,
        generation: GenerationId,
        policy: DrainPolicy,
    ) -> DisposalReport;
}
```

Important semantic requirements:

- `PreparedCatalog` is opaque, single-use and bound to its catalog instance.
- `commit` consumes the prepared token and cannot publish it twice.
- `abort` is idempotent for an uncommitted prepared token.
- `retire` is generation-specific and cannot revoke a different generation.
- read leases pin immutable catalog state and carry a revision.
- all errors are typed; cleanup errors are structured, not flattened into log-only warnings.

## 8. Contribution namespace rules

| Kind | Publication requirement |
|---|---|
| Agent tools | Stable public ID; dispatch through snapshot-pinned generation handle |
| Prompts | Included in the same request snapshot used for tool discovery |
| Skills | Resolved from the same catalog revision; content remains immutable per generation |
| Commands | Qualified IDs and generation-aware dispatch |
| Panels / views | GUI projection from committed catalog; TUI reports unsupported where appropriate |
| Services | Reuse ServiceRegistry generation/retirement primitives where compatible |
| Events | Subscriptions owned by GenerationId and closed during retirement |
| Context providers | Request snapshot determines visible provider generation |

Contribution descriptors are data. Runtime-specific callbacks are represented by generation-scoped handles and must not be invoked during catalog validation or commit.

## 9. BSH integration

The BSH host should stop using `install_with_lease` as the publication mechanism for Ferris-managed generations.

Recommended boundary:

- `HostContributionSink` becomes a descriptor adapter and staging participant.
- `ContributionCatalog` owns publication and generation ownership.
- Agent tool dispatch reads the catalog snapshot rather than independently registering colliding old/new tool names.
- Prompt and skill assembly receive the same request-scoped catalog lease as tool discovery.
- `PluginRegistry` becomes a projection/consumer of committed command and panel descriptors, or is adapted to consume a versioned immutable snapshot.
- GUI panels are reconciled from the committed snapshot; no GPUI work occurs inside catalog commit.
- TUI consumes supported contribution kinds and returns explicit unsupported diagnostics for GUI-only contributions.

If existing Agent/PluginRegistry APIs cannot consume a common immutable snapshot, introduce a narrow host adapter that prepares all projections and publishes one shared revision token. Do not claim atomicity while sequentially mutating unrelated registries.

## 9.1 BSH private-staging boundary (source-validated)

The current BSH implementation has two contribution installation paths. Both must converge on the catalog projection before Ferris-managed contributions can be considered atomically published.

### Manager-owned path

The Fiber-aware path in `crates/bsh/src/extension/host.rs`:

1. `ExtensionHost::apply_with_fibers` creates one `HostContributionSink`.
2. It builds a `Contributed` bundle per eligible extension and calls `sink.insert(extension_id, bundle)`.
3. It passes the sink to `ExtensionManager::apply`.
4. `HostContributionSink::apply` downcasts the live Agent and BSH `agent::plugins::PluginRegistry`, removes the bundle from its staging map, and calls `install_with_lease`.
5. `install_with_lease` mutates live Agent and registry state before the manager returns its `ActivationSet`.

The map named `bundles` is therefore only a hand-off cache, not a private candidate catalog. Removing a bundle from it does not stage publication.

### Direct legacy path

`ExtensionHost::apply` directly calls `contribution::install`, which delegates to `install_with_lease` and mutates the same live Agent and PluginRegistry surfaces without going through the manager sink.

This path must be explicitly classified during migration. It cannot remain an alternate Ferris publication authority. Either route Ferris-managed contributions through the same catalog-backed projection or retain this path only for a clearly separate legacy/non-Ferris registration class with documented ownership semantics.

### Side effects inside the current installer

`install_with_lease` currently performs all of the following in one function:

- Constructs `ExtensionTool` adapters and immediately calls `Agent::add_live_async_tool`; registration failures are logged and skipped.
- Registers commands and panels one by one in `agent::plugins::PluginRegistry`; conflicts are logged and skipped.
- Builds conditional prompt records and immediately appends them to Agent.
- Reads skill files through `Agent::add_live_skills_from_dir`, then derives the lease's skill list by comparing the Agent's live skill paths before and after mutation.
- Returns a `ContributionLease` whose owner is only the extension ID and whose revoke path removes live overlays and all PluginRegistry entries matching that owner string.

The candidate preparation code must therefore stop calling Agent mutators and PluginRegistry registration methods. In particular, skills must be loaded into candidate-owned immutable values without temporarily installing them into Agent merely to discover what was added.

### Prepared BSH candidate

The BSH preparation result should be a host-owned immutable value, conceptually:

```rust
struct PreparedBshContributions {
    generation: GenerationId,
    agent: AgentContributionSnapshot,
    commands: Arc<[PreparedCommand]>,
    panels: Arc<[PreparedPanel]>,
    plugin_tools: Arc<[PreparedLegacyTool]>,
    metadata: PluginInfo,
    runtime_handle: Arc<dyn Runtime>,
    prepared_lease: PreparedGenerationLease,
}
```

This is an ownership sketch, not a final signature. The exact contents may be split into typed sub-snapshots, but the following rules are mandatory:

- Every prepared value carries the exact `GenerationId` created for this activation attempt.
- Tool name, description, schema and adapter are built together from one descriptor and remain paired.
- Tool adapters are constructed with closed/unpublished admission. They must not be invocable merely because preparation succeeded.
- Prompt and context contributions are normalized into immutable records without appending them to Agent.
- Skills are parsed into candidate-owned `SkillContent` values without mutating Agent's live-skills overlay.
- Commands and panels are normalized into immutable descriptors without registering them into the live PluginRegistry.
- Duplicate names and invalid descriptors fail preparation. Do not warn-and-skip a partial candidate.
- Abort disposes only candidate-owned resources and leaves the current published root untouched.
- The prepared lease is generation-scoped; revocation of generation N must not remove or disable N+1 entries with the same extension/public IDs.

### One publication root, not coordinated mutation

A successful prepare must not update `Agent::live_tools`, `conditional_prompts`, `live_skills`, or the mutable PluginRegistry maps. Those existing APIs remain available for explicitly non-Ferris registrations during compatibility migration.

The commit operation should construct one immutable BSH publication root containing:

- the Ferris catalog snapshot/revision;
- the Agent-facing `AgentContributionSnapshot`;
- the BSH command/panel/legacy-plugin projection;
- the exact Generation handles referenced by executable entries.

The same root must back the Agent projection and PluginRegistry projection. Updating two independent `Arc<RwLock<...>>` pointers sequentially is not atomic, even if both swaps occur inside one BSH function. Readers must obtain their data from the same root/revision.

The root is swapped once under the catalog publication synchronization. Only after that linearization point may new requests and GUI/TUI projections observe the candidate. GPUI work, Agent callbacks, extension runtime calls and process I/O remain outside the publication critical section.

### Manager API migration

The current `ContributionSink::apply` API combines preparation and publication and returns a revocation lease only after mutating live state. It cannot express the required prepare/commit/abort lifecycle.

Do not overload its existing name with a partial semantic change. Introduce an explicit staged path (or a versioned replacement port) with these responsibilities:

1. Allocate the Generation before runtime start so all candidate handles can capture its identity.
2. Start/build the candidate runtime and obtain descriptors.
3. Prepare host projections privately; return an opaque prepared token.
4. Validate the whole candidate set against the expected current catalog revision.
5. Commit all candidate generations and projections through one publication root.
6. Attach the committed generation ownership to the returned activation handle.
7. On any pre-commit failure, abort only staged resources and preserve the old published generation.

The old `apply` path may remain temporarily for compatibility, but it must be explicitly marked as legacy and must not be used for Ferris-managed atomic replacement once the staged path is available.

## 10. Runtime-specific ownership

- Native Ferris runtime: one generation-scoped runtime handle.
- Process runtime: one generation owns a child process or process-tree handle unless the runtime explicitly shares a supervised process.
- MCP runtime: tool/session handles are generation-owned; transport process ownership may be shared only through an explicit host pool.
- Extism/WASM Component: store instance/store handles per generation; never share mutable guest state across generations implicitly.
- Cordis: generation owns its bridge session and effect scope.
- VS Code compatibility runtime: an extension generation is a host membership, not the Extension Host process itself. Removing one member must not terminate other members.

## 11. Failure matrix

| Failure point | Required result |
|---|---|
| Runtime construction/start | Candidate fails; old catalog unchanged |
| Contribution normalization | Candidate fails; old catalog unchanged |
| Duplicate/conflicting ID | Prepare fails; no partial publication |
| Health check | Candidate aborts; old catalog unchanged |
| Commit expected-generation mismatch | Conflict; no catalog mutation |
| Cancellation before commit | Candidate aborts; old remains active |
| Candidate cleanup failure | Record pending cleanup; old remains active |
| Old generation drain timeout | New remains active; old stays tracked as draining |
| Old runtime shutdown failure | New remains active; record retryable cleanup |
| Host crash after commit | Rebuild authoritative snapshot from durable package/policy state; reconcile runtime processes |
| Stale old lease revoke | No effect on new generation |

## 12. Observability and recovery

Every prepare/commit/abort/retire operation should emit structured lifecycle records containing:

- extension ID, generation ID, package digest;
- catalog revision and expected revision;
- runtime handle/process identity;
- operation and transition;
- duration and in-flight count;
- cleanup status and typed errors;
- retry count and next retry eligibility.

Pending cleanup must be queryable and retryable. It must not block a successfully committed replacement from serving new work, but it must remain visible to diagnostics and shutdown coordination.

## 13. Delivery slices

Each story is no larger than three working days:

1. **Catalog contract and identity types (2d):** define descriptor ownership, generation-scoped leases, snapshot/read-lease semantics and conflict rules.
2. **Private staging and validation (3d):** prepare immutable candidate snapshots; ensure no Agent/PluginRegistry mutation occurs during stage.
3. **Atomic publication and pinned dispatch (3d):** publish one revision and route new admissions through it; preserve old in-flight calls.
4. **BSH projections (3d):** migrate tools, prompts, skills, commands and panels to the shared catalog revision.
5. **Retirement and cleanup ledger (2d):** bounded drain, retryable disposal reports and stale-revoke protection.
6. **Fault injection and concurrency tests (2d):** prove failure atomicity, coherent request snapshots and compare-and-swap conflict behavior.

## 14. Acceptance criteria

- A candidate generation is absent from all public discovery and dispatch before commit.
- A failed candidate prepare leaves the old generation fully discoverable and invocable.
- A successful commit changes the visible catalog revision exactly once.
- A request pinned before commit consistently sees the old catalog; a request pinned after commit sees the new catalog.
- An old generation's cleanup cannot remove any new generation contribution with the same public ID.
- Conflicting contributions fail preparation instead of being silently skipped.
- Old in-flight calls drain or are explicitly reported/cancelled under policy.
- Cleanup errors remain queryable and retryable.
- Removing one VS Code extension member does not terminate a shared Extension Host with other active members.
- Tests cover concurrent replacement, stale revoke, partial preparation failure, commit conflict and cleanup failure.


## 15. Existing Agent and PluginRegistry constraints

A second source pass confirms that the catalog cannot be implemented only inside `HostContributionSink`:

- `Agent` currently stores live extension tools, conditional prompts and live skills in three distinct `Arc<RwLock<...>>` fields (`live_tools`, `conditional_prompts`, `live_skills`). These are independently mutable and do not share a revision token.
- Tool discovery/admission reads the live tool overlay separately from the base `ToolRegistry`. A replacement between prompt assembly and tool discovery can therefore expose different live states unless the request pins a common catalog view.
- `Agent::plugins` is `agent::agent::plugin::PluginRegistry`, the Agent's Arc-backed hook chain for LLM/tool/stream callbacks. It is not the extension-contribution registry and is not a separate by-value copy of the BSH contribution registry.
- The BSH extension-contribution registry is `agent::plugins::PluginRegistry`, a separate host-owned value passed to extension installation. It maintains maps for synchronous tools, panels and commands plus an owner map keyed by public name. It rejects duplicate public names and `remove_owner` removes every item matching the supplied owner string.
- In the current Ferris adapter, contributed extension tools are installed as `AsyncTool` wrappers into Agent's `live_tools`; contributed commands and panels are installed into the separate `agent::plugins::PluginRegistry`. Prompts and skills are installed into their own Agent live overlays.
- BSH's `ContributionLease` also removes live tools, prompts and skills through separate Agent methods. Those operations are not one atomic transaction.

Consequences for implementation:

1. Add one shared, versioned contribution view to the Agent request boundary; do not attempt to coordinate the existing three locks with sequential lock acquisition as a substitute for a single snapshot.
2. The request must pin that view before prompt/context assembly and retain it through tool dispatch for the whole logical turn or explicitly defined request scope.
3. Make the BSH `agent::plugins::PluginRegistry` (commands/panels, and any legacy synchronous plugin tools) a projection of the same committed catalog revision. It must not be a second authority with independent owner mutation. Keep the Agent hook registry (`agent::agent::plugin::PluginRegistry`) outside this projection unless a separate hook-contribution contract is approved.
4. Preserve existing non-Ferris tool/plugin registration APIs through adapters or a separate static layer; the new catalog must not silently change their collision or ownership semantics.
5. Treat `PluginRegistry::remove_owner` as unsuitable for generation replacement until ownership is changed to a generation identity and removal is conditional on that exact identity.


## 16. Strict candidate input normalization

A source audit of the current Skill APIs found that the obvious convenience path is not suitable for a fail-closed Ferris prepare phase:

- `SkillLoader::discover` logs and skips a directory when its `SKILL.md` metadata is invalid. A caller can receive a successful discovery result with an incomplete set.
- `SkillIndex::from_dir` delegates to that discovery behavior, so it inherits the skip-on-error semantics.
- `SkillIndex::from_metadata` inserts entries into a map keyed by skill name. Repeated names overwrite earlier entries rather than producing a duplicate error.
- `SkillIndex::load` does provide useful per-entry byte-limit, UTF-8 and digest-staleness checks, but it cannot recover entries already skipped or overwritten during discovery.

The Ferris candidate builder must not use `SkillIndex::from_dir` as its only validation boundary. Its strict path should:

1. Enumerate the declared skill root deterministically and reject unreadable directory entries.
2. Parse every discovered `SKILL.md` with `SkillLoader::parse_metadata_checked`; any invalid declared skill fails the candidate instead of being logged and skipped.
3. Detect duplicate skill names before constructing a map or index.
4. Load every validated skill body and retain the existing byte-limit, UTF-8 and digest checks.
5. Store the resulting `SkillContent` values in the unpublished candidate. Do not call `Agent::add_live_skills_from_dir` or inspect the live Agent skill list during prepare.

The same fail-closed rule applies to the other contribution kinds: normalize all descriptors before creating the immutable snapshot, validate public-name collisions across the shared BSH command/panel/tool namespace, and return a typed prepare error rather than partially accepting a candidate.

### Preserve policy diagnostics without partial publication

The existing `append_prompt` helper returns a `ConditionalPrompt` even when policy denies the capability, the text is empty, or the aggregate prompt budget is exceeded; it records a diagnostic and may produce an empty text value. The staged path must make this behavior an explicit policy decision rather than accidentally treating every diagnostic as a malformed descriptor:

- Capability denial remains a policy outcome and must not be bypassed by staging.
- Empty/over-budget prompt behavior must be specified consistently with the existing user-visible contract.
- Structural invalidity and duplicate identity are prepare errors.
- No prompt record becomes visible until the shared catalog root commits.

The implementation should separate pure normalization/validation from policy evaluation and from publication. Neither policy callbacks nor extension runtime calls may execute while the catalog publication lock is held.


## 17. Atomic publication root implementation boundary

The first BSH publication-root implementation is in `crates/bsh/src/extension/publication.rs`.

The root currently provides:

- One `RwLock<Arc<PublishedContributionSnapshot>>` as the publication pointer. Readers clone one immutable snapshot; writers serialize revision-checked commits. `publish_batch` commits a complete activation set with one revision and one pointer swap; `publish` is the single-candidate convenience wrapper.
- A monotonic host revision and compare-and-swap precondition. A stale writer receives a typed revision conflict and leaves the current root unchanged.
- One generation map keyed by `GenerationId`. Publishing a replacement removes only the prior generation with the same `ExtensionId`; retirement addresses the exact generation ID.
- One aggregate `AgentContributionSnapshot`, command projection and panel projection, all built before the publication pointer changes and carrying the same revision.
- Cross-generation public-name validation across tool, command and panel projections before commit.
- A host `AgentContributionSource` implementation, so the existing read-only Agent projection can point at this root instead of owning an independent snapshot pointer.
- A request view that clones one root and acquires every visible generation's `GenerationRequestLease` while holding the root read lock. Publication and retirement hold the write lock while changing generation admission and the root pointer.
- A candidate lifecycle reservation that makes abort and publication mutually exclusive, prevents a prepared candidate from being published into two roots, and prevents an aborted candidate from being reused. Batch candidates are all validated and the complete aggregate snapshot is built before any candidate is reserved or activated.
- A retired-generation handle that keeps the old candidate alive and permits finalization only after its request pins drain.

Commit ordering is deliberately constrained: build and validate the complete next snapshot first; reserve every candidate lifecycle (rolling back reservations if any candidate lost the race); while holding the writer lock close all replaced generations' admission; swap the root pointer once; activate all new candidates' tool adapters; then release the lock. Readers cannot observe the new pointer until the adapters are active. A request holding the previous root keeps its old snapshot and generation leases.

This is a publication-kernel slice, **not yet the live BSH migration**. The current `HostContributionSink::apply` still calls `install_with_lease` and mutates Agent/PluginRegistry overlays; `run_turn` still reads the legacy live stores and does not acquire `ContributionRequestView`. The next integration slices must route Ferris activation through this root, expose command/panel projections to GUI consumers, and pin the view at the agreed `run_turn` boundary. Until those changes land, the root's atomicity applies only to callers that explicitly use the new API.

The implementation does not close or shut down a shared runtime process when a generation is retired. Runtime/process ownership and cleanup-ledger retry remain separate lifecycle work.


## 18. Generation-scoped Agent visibility transitions

The publication root now supports `set_generation_agent_visible(expected_revision, generation_id, visible)`. This is an immutable projection update for one already-published generation, serialized with activation and retirement by the same root writer lock. A real visibility change creates one new root revision and one pointer swap; an idempotent transition returns the current snapshot without incrementing the revision. Stale revisions and unknown generation IDs fail without changing the root.

Visibility is intentionally split by contribution surface. Suspending a generation removes its tools, prompt fragments, conditional prompts and skills from the Agent projection. Its command and panel registrations remain in the host projections, matching the existing `ContributionLease::suspend_live` contract. The generation remains in the catalog and can be resumed under the same `GenerationId`; resume republishes its Agent projection rather than constructing a replacement generation.

The host lifecycle coordinator must order the two sides safely: on suspend, close/cancel/drain the generation's call admission before hiding its Agent projection; on resume, publish the Agent projection before reopening call admission. The publication root does not own the call tracker and does not perform runtime process shutdown. Request views already acquired keep their original immutable snapshot and generation pins; later request views observe the new projection revision.

This API is the synchronization primitive for the subsequent #498 activation migration. It does not by itself migrate the legacy live overlay or cached ReActEngine adapters; those consumers must be routed through the same request-pinned publication view in their respective integration slices.


## 19. Manager-owned generation identity and staged BSH activation

The manager now allocates one `Generation` for each activation and passes that exact identity through the additive `ContributionSink::apply_generation` hook. The original `apply` method remains available as the compatibility fallback for existing sinks. A generation-aware sink must use the supplied identity for every prepared adapter and its revocation lease; it must not allocate a second generation or substitute the extension ID.

The BSH manager-backed path overrides `apply_generation`: it consumes the prebuilt host bundle, constructs a private `PreparedBshContributions`, records the candidate by its `GenerationId`, and returns a manager lease that aborts an unpublished candidate or retires that exact published generation. It does not downcast or mutate the live Agent or PluginRegistry. After the complete manager plan succeeds, BSH verifies the candidate/activation pairs and publishes the full candidate set through one `publish_batch` call, then attaches the root's read-only Agent projection.

If candidate collection or publication fails, BSH calls `ActivationSet::unload_leases`: staged candidates are aborted, but the manager does not shut down runtime handles owned by the BSH extension host. The BSH resolver therefore wraps existing loaded and builtin runtimes with `LegacyAdapter::new_shared`; manager cleanup of those adapter memberships is a no-op for the inner runtime. Runtime instances constructed and owned by a normal manager resolver continue to use the owning `LegacyAdapter::new` shutdown behavior.

A retired candidate is retained by the publication root until its generation request count reaches zero. Reaping is retried on subsequent snapshot reads and request acquisitions. This prevents candidate-owned adapters from being finalized while an old request view still pins the generation. The separate #499 work item remains responsible for making the Agent's full logical turn hold such a request view across preparation, model iterations and tool dispatch.

The direct legacy `ExtensionHost::apply` path is unchanged by this slice. GUI command/panel consumers are also not migrated here; they remain the scope of #500.


## 19. GUI command and panel projections

The publication root is persistent for the lifetime of an `ExtensionHost`; the Agent projection and GUI surface readers share that same root. A manager-backed rebuild publishes the complete activation set with one `replace_all_batch` operation. Generations omitted from the new set (disabled, removed, failed eligibility or preset-excluded) are retired in the same revision. An empty activation plan publishes an empty set. A failed plan or failed staging attempt leaves the last committed root intact and the new Agent remains attached to that last-known-good root.

The root now publishes the full host-facing descriptors rather than lossy Agent registry summaries: `CommandSurface` retains the qualified command name, description and prompt template; `PanelSurface` retains the complete panel document/surface, theme, runtime, policy, trust, tool descriptors, workspace and package-root context. Panel surfaces also carry their owning `Generation` handle. This makes the GUI projection a faithful view of the same staged candidate that supplied the Agent contributions.

Manager-backed `ExtensionHost::command_surfaces`, `panel_surfaces` and `live_panel` read from the publication root. Once the manager activation path has been entered, the root is authoritative: a failed or omitted generation is not silently repopulated from the mutable loaded-package map. The direct legacy host path retains its loaded-map projection when no manager activation has been used. The separate synchronous `agent::plugins::PluginRegistry` remains intact for non-Ferris registrations; it is not merged into the Ferris root.

A mounted panel descriptor is not itself a long-lived request pin. Each panel document refresh and action obtains a short `GenerationRequestLease` before invoking the runtime and holds it until the operation completes. A stale mounted panel resolves its qualified ID against the current root before each operation. Tool actions are re-authorized against the current generation's tool descriptors and policy after resolution; a tool removed or narrowed by replacement cannot be invoked through an old panel document. If the panel disappeared or its generation has closed, the operation fails closed rather than falling back to the stale runtime. The host closes all published generations when it is replaced or dropped.

The GUI refreshes its command and panel readers after an Agent build commits the root. Initial panel mounting occurs after the initial Agent build, so the first mounted descriptors carry generation gates. The same refresh helper is used after later turn builds and permission rebakes; existing panel view entities retain their selected panel and interaction state while replacing the immutable surface descriptors. This refresh does not alter the Agent or PluginRegistry authority; it only re-reads the committed immutable GUI projections.
