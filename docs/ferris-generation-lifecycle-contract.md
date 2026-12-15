# Ferris Generation Lifecycle Contract

- **Status:** Proposed contract for implementation review
- **Date:** 2026-12-15
- **Scope:** Ferris Core, Ferris Runtime adapters, BSH extension host adapters
- **Tracking:** [Issue #476](https://github.com/open1s/bos/issues/476)
- **Related:** [Ferris Extension Platform Gap Analysis](ferris-extension-platform-gap-analysis.md), [Dynamic UI generation replacement](ferris-dynamic-ui-rfc.md#82-generation-replacement), [VS Code Extension Host](rfc/vscode-extension-host.md)

## 1. Purpose

Define one host-neutral lifecycle contract for every Ferris extension runtime: native Rust, declarative, process, MCP, Extism, WASM Component, Cordis, and the planned VS Code Extension Host.

The contract must make extension replacement failure-atomic, make every contributed resource generation-owned, and separate extension activation lifetime from shared runtime-process lifetime.

This is a normative design contract. The Rust names below are illustrative until the implementation story chooses final API shapes.

## 2. Non-goals

- Do not introduce a distributed transaction system.
- Do not require every runtime to implement hot code replacement internally.
- Do not equate an extension generation with an OS process or VS Code Extension Host.
- Do not make GPUI, BSH Agent, or TUI types part of ferris-core.
- Do not change package resolution, manifest format, or VS Code API coverage in this story.
- Do not promise rollback after the new generation has become authoritative.

## 3. Identity and ownership model

The following identities MUST remain distinct.

| Identity | Meaning | Owner |
|---|---|---|
| `ExtensionId` | Stable package identity from the manifest | Ferris package store |
| `ExtensionInstanceId` | One extension activated for one host/scope | Lifecycle authority |
| `GenerationId` | One immutable activation attempt and its resources | Lifecycle authority |
| `ContributionOwner` | Exact owner token attached to every contribution | Contribution registry |
| `RuntimeHandle` | One runtime instance/activation endpoint | Runtime adapter |
| `RuntimeProcessId` | Optional shared OS process or host-pool member | Runtime supervisor |

An extension may have more than one `ExtensionInstanceId` when the platform intentionally supports multiple scopes (for example, separate workspace or session instances). This RFC does not require scope multiplicity in the first implementation; it prevents a package ID from being mistaken for a universal process identity.

A `GenerationId` MUST be unique for an ExtensionInstanceId and MUST never be reused after failure, disposal, restart, or retry. A retry creates a fresh generation.

A contribution MUST be owned by exactly one `ContributionOwner`, whose identity includes the ExtensionInstanceId and GenerationId. Revocation MUST compare the exact owner token; it MUST NOT remove resources merely by extension ID, contribution ID, or display name.

A RuntimeProcessId MAY host multiple RuntimeHandles and multiple extension generations. Stopping one RuntimeHandle MUST NOT terminate a process while another live handle still owns it.

## 4. State machine

Each generation follows this state machine:

```text
                 prepare succeeds
      Preparing ----------------------> Prepared
          |                                |
          | start / validate fails         | commit wins
          v                                v
        Failed                           Active
          |                                |
          | cleanup                       | replacement / disable
          v                                v
      Disposed                         Draining
                                           |
                                  in-flight work reaches
                                  zero or deadline expires
                                           |
                                           v
                                      Disposing
                                           |
                              +------------+-----------+
                              |                        |
                         all cleanup ok          cleanup failures
                              |                        |
                              v                        v
                          Disposed               CleanupPending
                                                       |
                                                reconciliation
                                                       |
                                                       v
                                                   Disposed
```

Rules:

- `Preparing` and `Prepared` are non-serving. No external request may dispatch to their contributions.
- Only the committed generation is `Active` for an ExtensionInstanceId.
- `Draining` rejects new work but allows already admitted work to finish until its deadline.
- `Disposing` revokes generation-owned resources and stops the runtime handle.
- `CleanupPending` is terminal for authority but not for resource cleanup. It MUST NOT become active again.
- `Failed` records a failed preparation. Cleanup is still attempted and may transition to `CleanupPending`.
- A disposed or failed generation is never resurrected.

The lifecycle authority MUST expose one authoritative generation per ExtensionInstanceId. During preparation, the previous generation remains authoritative.

## 5. Prepare / Commit / Abort

### 5.1 Prepare

Preparation MUST occur without changing the active generation.

1. Validate immutable package metadata and runtime compatibility.
2. Allocate a fresh GenerationId and generation-scoped owner token.
3. Create a staging contribution namespace for that owner.
4. Create and start a RuntimeHandle.
5. Let the runtime produce contributions; validate and register them in the staging namespace.
6. Resolve and validate required services/dependencies and policy grants.
7. Run bounded readiness/health checks defined by the runtime adapter.
8. Mark the generation `Prepared`.

Preparation MUST NOT:
- replace the active dispatch table;
- expose staged commands, tools, services, panels or other contributions to normal consumers;
- revoke old-generation resources;
- mutate unrelated extension registrations.

Preparation may fail at any step. Abort revokes only the staging owner and shuts down only the newly created RuntimeHandle. Cleanup failures are recorded; they MUST NOT be silently discarded.

### 5.2 Commit

Commit is the single authority-switch point.

The lifecycle authority MUST:
1. Verify the prepared generation is still valid and the expected active generation has not changed.
2. Atomically publish the new contribution view and update the authoritative GenerationId.
3. Mark the new generation `Active`.
4. Mark the prior generation `Draining`.
5. Emit a committed lifecycle event with old/new generation IDs and a correlation ID.

The contribution registry MUST provide an atomic view switch (or an equivalent serialized operation that is externally indistinguishable from one). Consumers MUST NOT observe a mixed state where some contribution kinds resolve to the new generation while others still resolve to the old generation.

Commit MUST use compare-and-swap or an equivalent per-instance serialization check against the expected active generation/revision. A stale prepare MUST fail commit and enter Abort.

### 5.3 Abort

Abort is valid only before commit.

Abort MUST:
- keep the previous active generation unchanged;
- remove all staged registrations owned by the attempted generation;
- cancel and stop its RuntimeHandle;
- collect all revoke/shutdown failures;
- record a disposal report and transition to `Disposed` or `CleanupPending`.

Abort MUST be idempotent. Repeating it MUST NOT affect the active generation or any other owner.

### 5.4 Retire old generation after commit

After commit, the previous generation is no longer authoritative.

1. Stop accepting new work for the old generation.
2. Drain in-flight calls to a bounded deadline.
3. Cancel remaining calls at the deadline.
4. Revoke its contributions using the exact old ContributionOwner.
5. Stop its RuntimeHandle.
6. Release its runtime-process membership; terminate the OS process only if the supervisor determines no other member requires it.
7. Record all cleanup outcomes.

If old-generation cleanup fails after commit, the new generation remains authoritative. The manager MUST NOT roll back to an old generation that may already be partially disposed. Failed resources are tracked for retry/reconciliation.

## 6. Contribution registry contract

The existing `ContributionSink::apply` returns a `ContributionLease`, but the current interface does not expose an explicit prepare/commit boundary. The implementation MUST evolve this seam (or add a generation-aware sibling interface) to express staging.

Minimum conceptual operations:

```rust
trait StagedContributionSink {
    async fn stage(
        &self,
        owner: ContributionOwner,
        contributions: Vec<Contribution>,
        context: &mut ContributionContext<'_>,
    ) -> Result<StagedContributionLease, ExtError>;

    async fn commit(
        &self,
        owner: ContributionOwner,
        expected_active: Option<GenerationId>,
    ) -> Result<CommitReceipt, ExtError>;

    async fn revoke(
        &self,
        owner: ContributionOwner,
        context: &mut ContributionContext<'_>,
    ) -> Result<DisposalReport, ExtError>;
}
```

The final API may differ. Its semantics MUST satisfy:

- Staged entries are invisible to ordinary dispatch and lookup.
- Duplicate logical contribution IDs may coexist in different staged generations, but only one generation is authoritative for an ExtensionInstanceId.
- Commit publishes all contribution kinds for the generation as one logical transaction.
- Revoke is exact-owner, idempotent and safe when a newer generation is already active.
- In-flight calls retain their admitted generation identity; new calls resolve against the current active generation.
- Every contribution kind has an explicit owner and cleanup path. No registration may rely on best-effort removal by string ID alone.

A contribution kind that cannot be staged MUST NOT silently bypass the contract. It must either gain staging support or be explicitly declared non-replaceable and force a controlled host restart for replacement.

## 7. Runtime adapter contract

Runtime adapters MUST expose an activation-scoped handle distinct from any shared process supervisor.

Conceptual lifecycle:

- `create`: allocate a new RuntimeHandle for one generation.
- `start`: start/initialize the extension instance and return declared contributions.
- `ready`: complete adapter-specific readiness checks.
- `cancel`: stop admitting new work and cancel in-flight work for this handle.
- `shutdown`: release this handle and its resources; bounded by a deadline.
- `health`: optional bounded health/readiness query.

For a runtime that cannot host two versions concurrently, its adapter MUST declare replacement as restart-required. The lifecycle authority can then use a controlled restart strategy, but it MUST report the weaker availability guarantee; it must not claim failure-atomic live replacement.

For a shared VS Code Extension Host, RuntimeHandle maps to an extension membership/activation inside the host. RuntimeProcessId maps to the child process. Removing one membership must not kill the shared process while other memberships remain.

## 8. Concurrency and cancellation

- Lifecycle mutations are serialized per ExtensionInstanceId, or use a revision/CAS contract with equivalent correctness.
- Independent ExtensionInstanceIds MAY prepare and commit concurrently.
- No manager, registry, runtime-supervisor or session lock may be held across arbitrary extension code, GUI round-trips, or unbounded I/O.
- Cancellation before commit MUST trigger Abort.
- Cancellation after commit MUST NOT silently revert authority; it becomes a request to drain/disable the committed generation or an explicit post-commit error.
- A commit receipt is the durable/observable boundary. Callers must be able to distinguish not-committed, committed, and committed-with-cleanup-pending outcomes.
- Timeouts are deadlines, not fire-and-forget cancellation. The supervisor must observe child termination/reap outcomes.

## 9. Error and disposal reporting

A lifecycle operation MUST preserve the primary failure and all cleanup failures.

Conceptual result:

```rust
struct LifecycleOutcome {
    authority: AuthorityOutcome, // unchanged | switched { old, new }
    generation: GenerationId,
    cleanup: Vec<CleanupFailure>,
    correlation_id: CorrelationId,
}
```

A `DisposalReport` SHOULD identify:
- ExtensionInstanceId and GenerationId;
- each contribution owner/resource kind;
- revoke, cancel, shutdown and process-membership release outcomes;
- deadline/timeout information;
- retryability and reconciliation state;
- primary operation and correlation IDs.

Best-effort cleanup MUST continue after an individual failure. Errors MUST be aggregated rather than returning only the first and discarding the rest. The original activation/commit error remains the primary error.

The current `ExtensionManager::apply` path uses a cleanup helper that discards shutdown errors; the reload path has a collect-errors helper. The implementation must unify these semantics. The current `build_activation` contribution-apply failure path also discards runtime shutdown failure and must be corrected.

## 10. Events and observability

Lifecycle events SHOULD include:
- `extension.generation.preparing`
- `extension.generation.prepared`
- `extension.generation.committed`
- `extension.generation.aborted`
- `extension.generation.draining`
- `extension.generation.disposed`
- `extension.generation.cleanup_pending`
- `extension.generation.reconciled`

Every event includes host/instance/generation identity, package version, runtime kind, correlation ID, timestamp, policy decision reference and outcome. Do not include secrets or arbitrary extension payloads in lifecycle telemetry.

The lifecycle state and disposal report are authoritative. UI dashboards and logs are projections; they must not independently infer active generation.

## 11. Crash recovery and reconciliation

The implementation must define which lifecycle facts are persisted. At minimum, after process restart the host must not trust stale in-memory leases or assume an old child process is gone.

The supervisor MUST reconcile:
- orphaned runtime processes and IPC endpoints;
- generations that were preparing or draining at host crash;
- committed generation identity against the contribution registry/store;
- cleanup-pending resources;
- stale owner tokens and expired host/session identities.

A generation that cannot be proven active after restart MUST NOT be exposed as active. Recovery may re-prepare the desired package version as a new GenerationId.

## 12. Compatibility and migration

The first implementation MUST preserve the existing public `ExtensionManager::apply`, `reload`, `Activation`, `ActivationSet`, `ContributionSink` and `ContributionLease` behavior until an explicit migration plan is approved.

Prefer an additive internal interface or adapter during migration. Do not break downstream implementors without a deliberate SDK/API version change.

Migration sequence:
1. Add lifecycle identities, state model and tests without changing runtime behavior.
2. Add generation-aware staging to BSH contribution sinks.
3. Implement a manager-owned prepare/commit/abort coordinator.
4. Migrate native Ferris runtime adapters and all contribution kinds.
5. Add shared-process membership semantics for process/MCP/VS Code host runtimes.
6. Remove the legacy non-atomic reload path only after all adapters conform.

## 13. Conformance tests

The contract is not complete until tests prove:

1. New runtime start fails: old generation remains active.
2. Contribution staging fails: old generation remains active; staged resources are revoked.
3. Readiness check fails: old generation remains active.
4. Commit CAS conflicts: new attempt aborts; current authority is unchanged.
5. Commit succeeds: all contribution kinds switch together.
6. Old-generation revoke fails: new generation remains active; cleanup is pending and observable.
7. Old-generation shutdown fails: error is recorded; no authority rollback occurs.
8. Stale old-generation revoke cannot remove a new-generation registration with the same logical ID.
9. Concurrent replacement attempts cannot produce mixed generations.
10. Cancellation before commit aborts; cancellation after commit preserves the commit outcome.
11. Shared runtime process survives removal of one member while another member remains active.
12. Host crash/restart reconciles orphaned processes and stale generation state.

## 14. Implementation stories

Each story is independently reviewable and no larger than three working days.

| Story | Estimate | Deliverable |
|---|---:|---|
| Contract review and state model | 2d | This RFC accepted; public/internal API boundary decided |
| Generation identity and lifecycle types | 2d | Opaque IDs, states, receipts and reports; no behavior migration yet |
| Staged contribution registry | 3d | Non-serving stage namespace and atomic authority switch |
| Manager prepare/commit/abort | 3d | Failure-atomic replacement and per-instance concurrency |
| Cleanup aggregation and reconciliation | 2d | Complete reports, pending cleanup queue and retry semantics |
| Runtime-handle/process membership | 3d | Shared-process ownership separated from activation handles |
| Conformance and failure-injection suite | 3d | Required tests above; native and process runtimes pass |

## 15. Acceptance criteria for this RFC

- Every runtime kind can map its lifecycle to the same generation contract or explicitly declare restart-required replacement.
- Every contribution is generation-owned and exact-owner revocable.
- A failed pre-commit replacement leaves the previous generation authoritative.
- A successful commit has one observable authority-switch point.
- Post-commit cleanup failures never cause unsafe rollback.
- Runtime process lifetime is not conflated with package activation lifetime.
- Cleanup errors are never silently discarded.
- Cancellation, concurrency, crash recovery and stale cleanup have explicit tests.
- The design does not claim implementation or test completion until verified by code and CI.
