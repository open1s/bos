# Ferris Capability Provider: Architecture and Implementation Design

- **Status:** Proposed — implementation-ready design pending API review
- **Date:** 2026-12-30
- **Scope:** Ferris Core/SDK, Ferris runtime adapters, BSH extension host, Capability System, Artifact service, Federation, GUI/TUI integration
- **Related:** [Ferris Capability Provider Extension Architecture](ferris-capability-provider-extension-architecture.md), [Ferris Contribution Catalog and Atomic Publication](ferris-contribution-catalog.md), [Ferris Generation Lifecycle Contract](../ferris-generation-lifecycle-contract.md), [Model Capability Discovery](../model-capabilities.md)
- **Tracking:** GitHub issue to be added
- **Compatibility baseline:** Existing Manifest 2.0 and legacy extension manifests; existing `model-provider` behavior remains unchanged.

## 1. Executive decision

BSH SHALL support image creation/editing, video generation/analysis, audio, vision, embeddings, 3D and future provider-backed capabilities through Ferris extensions and the existing Capability System.

The design is **modality-neutral**:

1. Ferris owns package, manifest, runtime and extension-generation lifecycle.
2. An extension contributes one or more executable capability providers.
3. The BSH integration layer adapts each contribution to the existing `capability::CapabilityProvider` contract.
4. Capability Catalogue, Assembly and Workspace remain the semantic discovery, composition, policy and invocation surfaces.
5. Large/binary data is exchanged through host-managed artifacts, not unbounded inline JSON/Base64.
6. Every registration and invocation is bound to the exact extension generation.
7. Federation reuses the same capability and artifact semantics with explicit remote authorization.

Do not add an ImageRuntime, VideoRuntime, AudioRuntime or a new Ferris RuntimeKind per modality. Do not introduce a second independently mutable provider registry. Do not redefine the existing `model-provider` contribution: it remains the legacy model-settings/provider-configuration surface.

This document turns the architecture RFC into an implementation design. Rust names and signatures marked **proposed** are design targets, not claims that these APIs already exist. Before implementation, align names and ownership with the actual crate APIs rather than forcing the illustrative signatures verbatim.

## 2. Goals and non-goals

### 2.1 Goals

- Declare executable providers in Manifest 2.0 and preserve them through the canonical normalization path.
- Contribute typed handlers from Rust, Process (Python/Node), and WASM Component extensions.
- Reuse existing capability descriptors, catalogue, assembly, workspace and policy enforcement.
- Support unary, streaming and long-running job invocation semantics.
- Provide bounded events, backpressure, deadline propagation and invocation-scoped cancellation.
- Provide host-mediated artifact upload/download, integrity, authorization, retention and provenance.
- Publish provider entries atomically with all other contributions from one extension generation.
- Make provider readiness, health, usage and failure observable without leaking secrets.
- Permit future federation without changing the local capability contract.
- Preserve old manifests, existing providers and existing extension runtime behavior.

### 2.2 Non-goals

- Defining vendor-specific inference APIs or model schemas in BSH Core.
- Owning model weights, GPU scheduling or inference engines in `ferris-core`.
- Making every provider implement streaming or durable jobs.
- Guaranteeing that a remote vendor stops compute when local cancellation is requested.
- Promising job recovery across BSH restart in the first delivery.
- Exposing arbitrary host paths, raw credentials or unrestricted network access to extensions.
- Treating capability discovery as authorization.
- Replacing the Contribution Catalog or Generation Lifecycle work.

## 3. Current-state findings and implementation implications

The source-grounded architecture review identifies the following constraints. Revalidate exact symbols against the target branch when each story starts.

| Area | Current foundation / gap | Required change |
|---|---|---|
| Manifest | Manifest 2.0 uses generic `ContributionSpecV2 { kind, id, payload }`; conversion to the legacy normalized representation rejects unrecognized kinds | Add a first-class normalized capability-provider contribution; no subsystem may parse raw manifests independently |
| Legacy manifest | Existing contribution enums and `model-provider` semantics exist | Preserve old parsing and behavior; add optional legacy parity only if the current normalization design requires it |
| SDK | `ContributionSpec::model_provider()` exists; no typed capability-provider authoring contract | Add capability-provider contribution builder and handler registration contract |
| Extension | `Extension` exposes generic lifecycle/invocation seams | Add typed handler contribution without exposing BSH internals |
| Runtime | Builtin, Process, Cordis, WASM Component and other runtime families exist | Reuse runtime families; add protocol bridges where required, not modality-specific runtime kinds |
| Capability | `CapabilityProvider`, descriptors, catalogue, assembly and workspace exist | Adapt Ferris contributions into the existing provider contract |
| Events | Feature declarations include streaming/progress/cancellation concepts, but provider execution needs a complete event path | Add backward-compatible event-aware invocation and enforce terminal semantics |
| Artifacts | Capability content supports inline forms; Federation has artifact-related foundations | Converge local and remote artifact contracts and provide authorized streaming |
| Publication | Contribution Catalog / Generation contracts define atomic publication and exact ownership | Provider projections and dispatch handles join the same publication snapshot |
| UI | BSH surfaces consume capabilities/artifacts through host APIs | Add safe artifact preview and job presentation without coupling providers to GPUI |

### 3.1 Compatibility rule

The new contribution kind is `capability-provider`. Existing `model-provider` is not an alias and must not be silently migrated to executable capability providers. Existing model settings, endpoint configuration and old manifests must continue to work.

### 3.2 Canonical normalization rule

There must be one validated normalized manifest/contribution representation. Do not independently parse the raw Manifest 2.0 payload in activation, provider registration, permissions and UI code. Unknown contribution kinds must fail validation before activation/publication with a structured diagnostic.

## 4. Conceptual architecture and ownership

```text
Extension package / Manifest
          |
          v
Ferris manifest validation + normalized contributions
          |
          v
Ferris Extension Generation + RuntimeHandle
          |
          | capability-provider contribution(s)
          v
BSH Ferris Capability Adapter
          |
          | generation-owned provider projection
          v
PublishedContributionRoot (single publication authority)
          |
          +---- Capability catalogue view
          |          |
          |          v
          |     Assembly / policy / provider selection
          |          |
          |          v
          |     WorkspaceRuntime invocation
          |
          +---- Agent / command / panel / other projections
          |
          v
Provider handler in Native / Process / Cordis / WASM
          |
          +---- bounded events / jobs
          +---- host-mediated Artifact Service
          +---- usage and diagnostics
```

### 4.1 Responsibilities

**Ferris Core**
- Defines contribution kind and normalized manifest representation.
- Validates static contribution shape and runtime compatibility.
- Owns extension and generation lifecycle identities.
- Does not depend on Capability, Agent, GPUI, provider vendor SDKs or artifact storage implementation.

**Ferris SDK**
- Offers provider contribution builders and typed handler interfaces.
- Defines host-neutral invocation context, event and artifact handle semantics.
- Does not expose BSH host registries or internal UI/Agent types.

**Runtime adapters**
- Deliver capability protocol messages to the extension implementation.
- Enforce message framing, size limits and protocol version negotiation.
- Do not decide capability policy or own the publication catalogue.

**BSH integration layer**
- Builds the Ferris Capability Adapter.
- Converts normalized contributions and handler registrations into provider entries.
- Attaches exact generation ownership and request leases.
- Publishes the provider projection only through the existing publication root.

**Capability System**
- Owns capability discovery, descriptors, composition, authorization integration, invocation semantics and provider-independent errors.
- Does not depend on Ferris concrete runtime types.

**Artifact Service**
- Owns artifact IDs, custody, byte streams, validation, access checks, retention and provenance.
- Does not expose storage-root paths as public identity.

**UI**
- Renders capability/job state and safe previews from host-provided metadata.
- Does not parse arbitrary provider binary output or access provider storage directly.

### 4.2 Identity model

Keep these identities distinct:

| Identity | Meaning |
|---|---|
| ExtensionId | Stable package identity |
| ExtensionInstanceId | One activation scope in a host/workspace/session |
| GenerationId | One unique immutable activation attempt |
| ContributionOwner | Exact ExtensionInstanceId + GenerationId owner token |
| ProviderId | Stable provider identity within its declared namespace |
| CapabilityId | Public operation identity |
| InvocationId | One execution attempt |
| JobId | Optional public handle for a long-running invocation; may be InvocationId or an opaque projection |
| ArtifactId | Opaque host-issued artifact identity |
| RuntimeHandle | Generation-scoped runtime execution endpoint |
| RuntimeProcessId | Optional process identity that may host multiple runtime handles |

A package version is not a GenerationId. A retry or reinstall creates a new generation even when package metadata is identical. ProviderId stability must not erase generation ownership.

## 5. Manifest and descriptor design

### 5.1 Contribution declaration

Manifest 2.0 declares a provider contribution using the generic contribution envelope:

```toml
schema_version = "2.0"

[[contribution]]
kind = "capability-provider"
id = "image"

[contribution.payload]
descriptor = "providers/image.json"
handler = "image"
protocol = "1"
```

The exact TOML representation must match the existing Manifest 2.0 parser's current shape; this snippet is conceptual. The descriptor path is package-relative, canonicalized, bounded and must not escape the extension package root. The handler key binds the descriptor to a runtime-exposed handler, not to an arbitrary host symbol.

One extension may contribute multiple providers. One provider may expose multiple capabilities. A capability may be implemented by multiple providers. Duplicate identity rules must be explicit and deterministic.

### 5.2 Descriptor model

Reuse the existing `CapabilityDescriptor` and its validation machinery. Do not create a parallel modality descriptor hierarchy. The provider contribution contains provider metadata and references one or more capability descriptors.

Each capability descriptor should declare, using existing fields where possible:

- stable CapabilityId and descriptor/API version;
- human-readable name and description;
- input JSON Schema and output content types/schema;
- required permissions and risk classification;
- supported execution features (streaming, progress, cancellation, jobs);
- resource constraints (input size, output size, concurrency, deadline bounds);
- optional provider/model selection hints that are not treated as policy;
- visibility/discoverability and federation eligibility, if supported by existing policy.

Example capability identifiers (illustrative, not pre-registered constants):
- `ai.image.generate`, `ai.image.edit`, `ai.image.upscale`
- `ai.video.generate`, `ai.video.analyze`
- `ai.audio.transcribe`, `ai.audio.generate`
- `ai.vision.describe`, `ai.vision.detect`, `ai.vision.ocr`
- `ai.embedding.create`, `ai.3d.reconstruct`

Do not encode vendor or model names into CapabilityId. Provider/model selection belongs in provider configuration or validated invocation input, with policy controlling allowed values.

### 5.3 Validation

Validation occurs in layers:

1. **Package validation:** descriptor path exists, stays within package root, is size-bounded and parses.
2. **Schema validation:** required fields, supported schema version, JSON Schema validity and bounded complexity.
3. **Contribution validation:** unique contribution IDs and valid handler binding.
4. **Capability validation:** IDs, schemas, output types, permissions, feature declarations and limits are valid.
5. **Runtime handshake:** the active runtime exposes the declared handler and protocol version.
6. **Publication validation:** duplicate conflicts, policy and generation ownership are checked before commit.

The runtime MUST NOT broaden declared permissions, capability IDs, input/output schemas, limits or supported features. A mismatch fails activation before publication. Descriptor validation must not execute extension code inside the publication critical section.

## 6. SDK and runtime authoring contract

### 6.1 Rust authoring API

Proposed semantic surface:

```rust
#[async_trait]
pub trait CapabilityHandler: Send + Sync {
    fn descriptors(&self) -> Vec<CapabilityDescriptor>;

    async fn invoke(
        &self,
        call: CapabilityCall,
        context: ExtensionInvocationContext,
        events: CapabilityEventSink,
    ) -> Result<CapabilityOutput, ExtensionCapabilityError>;

    async fn cancel(
        &self,
        invocation_id: InvocationId,
    ) -> Result<(), ExtensionCapabilityError>;
}
```

The actual trait must follow current async-trait, object-safety and lifetime conventions in the workspace. If the existing provider interface has borrowed call data, avoid unnecessary cloning. A handler is registered as a typed contribution during extension activation and becomes owned by that activation generation.

The SDK should provide:
- descriptor builders and validation helpers;
- typed invocation input/output helpers where useful, while retaining schema validation at the host boundary;
- event sink and progress helpers;
- authorized artifact upload/read handles;
- cancellation/deadline context;
- structured errors and diagnostics;
- a minimal example extension and conformance test harness.

### 6.2 Process protocol

Python and Node/TypeScript use the existing Process runtime family. Define a versioned capability protocol over the existing process transport; do not create separate Python and Node semantics.

Protocol messages must include:
- protocol version and handshake;
- provider/handler identity;
- invocation ID and sequence;
- invoke request and structured response;
- event/progress/output chunk;
- cancel request and acknowledgement;
- artifact upload/download stream negotiation;
- health/readiness and structured error.

Use length-bounded framed messages or the existing transport's established framing. Never assume one stdout line equals one complete message unless that is already the Process protocol contract. Stdout reserved for protocol must not be polluted by extension logs; logs go to stderr or a host logging channel.

Python and TypeScript SDKs wrap this protocol. The host remains authoritative for schema, permission, quota and artifact checks.

### 6.3 WASM Component

Extend the existing versioned WIT world rather than inventing a second WASM host. WIT interfaces must express descriptor discovery, invocation, bounded events, cancellation and host-mediated artifact handles. Keep filesystem/network access capability-based and subject to the existing WASM sandbox policy. Version the world and negotiate supported features so older components remain loadable.

### 6.4 Native/Builtin

Native handlers use the same semantic contract and are trusted code within the host process. They still pass through descriptor validation, policy, invocation accounting, generation ownership and artifact authorization. Native status must not become an implicit permission bypass.

## 7. Ferris Capability Adapter and atomic publication

### 7.1 Adapter responsibility

A BSH-side adapter implements the existing `capability::CapabilityProvider` and binds it to one exact Ferris generation. Conceptual state:

```rust
struct FerrisCapabilityProvider {
    provider_id: ProviderId,
    owner: ContributionOwner,
    generation: Arc<Generation>,
    runtime: Arc<dyn Runtime>,
    descriptors: Arc<[CapabilityDescriptor]>,
    active_calls: InvocationTable,
}
```

This is illustrative. Prefer existing runtime handles and ownership types over storing a second Generation owner. Avoid retaining redundant references that can outlive the generation incorrectly.

Adapter methods:
- `id()`: stable ProviderId scoped by ExtensionInstanceId.
- `kind()`: Ferris provider kind.
- `describe()`: validated generation-owned descriptors.
- `activate()/deactivate()`: provider-local resources only; never start, stop or dispose the Ferris Generation or shared RuntimeProcess.
- `invoke()`: acquire exact GenerationRequestLease, validate descriptor/operation and dispatch through the generation RuntimeHandle.
- event-aware invoke: route bounded events while holding the lease until terminal completion.
- `cancel()`: locate the invocation in the exact generation and forward cancellation to that invocation only.
- `health()`: combine runtime health and provider readiness without exposing secrets.

### 7.2 One publication authority

The provider entry, dispatch handle and ownership metadata must be prepared in the same candidate `PreparedBshContributions` as Agent, command, panel and other extension contributions.

The existing `PublishedContributionRoot` is the single publication authority:
- candidate state remains invisible during prepare;
- validation and conflict detection complete before commit;
- one immutable snapshot/revision contains all contribution projections;
- commit has one linearization point / pointer switch;
- capability catalogue/provider views derive from that committed snapshot;
- no separately mutable Ferris provider registry is introduced;
- abort discards candidate-owned entries only;
- retirement revokes only the exact ContributionOwner.

No extension callback, process I/O, async activation/deactivation or UI work may run while holding the publication lock. Do not mutate the live Capability Catalogue before or after the root commit as a second publication step.

### 7.3 Request admission and generation pinning

Admission must resolve the provider and pin the generation from the same published snapshot:

1. Read/pin the current publication snapshot.
2. Resolve the provider dispatch entry from that snapshot.
3. Acquire the exact GenerationRequestLease while respecting publication synchronization.
4. Reject if that generation is closed/revoked.
5. Validate policy and invocation limits.
6. Dispatch through the pinned generation.
7. Hold the lease until terminal completion and required cleanup.

A provider lookup followed by an unrelated second generation lookup is forbidden. Existing request admitted against generation N may finish against N after N+1 commits; new admissions must not enter N after commit.

### 7.4 Retirement

On replacement/unload:
- remove generation N from new admission through publication;
- mark N draining;
- retain N's runtime/handler while admitted requests hold leases;
- apply configured drain deadline;
- cancel remaining invocations according to policy;
- dispose provider-local resources;
- release runtime handle only when all generation-owned resources are released;
- record cleanup failures as observable retryable cleanup state.

Stopping a RuntimeProcessId is permitted only when no live RuntimeHandle still owns that process.

## 8. Invocation, events and long-running jobs

### 8.1 Modality-neutral invocation

A CapabilityCall must not assume chat-completion fields, token output or a specific modality. It carries:
- InvocationId;
- CapabilityId and optional operation;
- validated structured input;
- invocation context (principal, workspace, task/turn, deadline, cancellation, trace, delegation and policy decision);
- host-side provider/generation binding;
- event stream;
- terminal CapabilityOutput or structured error.

Host-side identity and authorization metadata must not be forgeable through extension input.

### 8.2 Execution modes

| Mode | Semantics | Examples |
|---|---|---|
| Unary | One request, one terminal result | embedding, OCR, classification |
| Streaming | Bounded events and partial chunks before terminal result | audio, live vision, frame processing |
| Long-running job | Accepted invocation with independently observable progress/result | video generation, 3D reconstruction, batch jobs |

A long-running job is still an invocation owned by a provider generation. Conversation completion does not implicitly cancel a job; cancellation follows the caller's explicit job policy.

### 8.3 Event contract

Proposed events:
- Started;
- Progress (fraction and/or completed/total/unit/message);
- OutputChunk (sequence, declared content type and bounded content);
- ArtifactAvailable (authorized ArtifactRef);
- Warning (stable code and safe message);
- Completed (authoritative final output);
- Failed (structured error);
- Cancelled;
- TimedOut.

Every event carries InvocationId, monotonically increasing sequence and trace/correlation context. Exactly one terminal outcome is allowed. Progress is advisory. Output chunks are bounded and content-typed. The final result is authoritative.

Add a backward-compatible default event-aware method to the existing provider trait. The default calls existing `invoke()` and emits only the terminal result. Existing providers must not be forced to claim streaming/progress support.

### 8.4 Backpressure and event delivery

- Use bounded queues with per-provider and global limits.
- Coalesce replaceable progress updates; do not silently drop terminal outcomes.
- Apply a defined policy for slow consumers (pause producer where possible, drop/coalesce only advisory progress, or fail with an explicit resource-limit error).
- Bound chunk size, total buffered bytes, event count and event retention.
- Preserve ordering per invocation.
- Do not let one blocked consumer stall unrelated invocations.
- Expose sequence cursors for job event resumption while retained.

### 8.5 Cancellation and deadlines

- Caller cancellation is authoritative for local execution.
- Workspace dispatch observes cancellation while awaiting provider work, not only before dispatch.
- Cancellation is idempotent and forwarded exactly once per invocation (retries at the transport layer must preserve idempotency).
- Deadline expiry stops waiting and initiates bounded provider cancellation/cleanup.
- Distinguish cancellation requested, cancellation acknowledged and provider computation confirmed stopped. Do not claim remote vendor compute stopped without evidence.
- A provider that cannot cancel must declare that limitation; host still enforces local waiting/resource limits.

### 8.6 Job API

Proposed host operations:
- get status;
- subscribe to events after sequence;
- get terminal result;
- cancel job.

First implementation may use in-memory bounded job state. Durable restart recovery is a separately advertised capability and is not promised until job persistence and provider recovery semantics exist. Job ownership, retention, authorization and generation retirement behavior must be specified before claiming durability.

## 9. Artifact contract and service

### 9.1 ArtifactRef

Use one shared artifact descriptor for local Capability outputs, Ferris providers and Federation. Proposed fields:
- opaque ArtifactId;
- media type and optional format;
- size in bytes when known;
- digest algorithm and digest (SHA-256 or stronger approved algorithm);
- display name;
- created/expiry/retention metadata;
- opaque custody/storage reference;
- provenance (provider, invocation and input artifact references) where policy permits.

Do not expose absolute paths or raw storage URLs as public artifact identity. Any URI is opaque and resolved by the host Artifact Service after authorization.

### 9.2 Content and transfer

Keep small bounded inline Text/JSON/File/Image compatibility forms. Enforce host-defined inline size limits. Large images, videos, audio, 3D, point clouds and image sequences use ArtifactRef.

Artifact Service requirements:
- streaming upload/download without whole-file buffering;
- chunked transfer, integrity verification and resumable transfer where supported;
- quota, maximum size and concurrency enforcement;
- MIME and format validation independent of filename;
- access control based on principal, workspace, invocation and delegation;
- retention, expiry and garbage collection;
- safe preview metadata;
- provenance and audit events;
- revocable, scoped read/write handles for extensions.

Artifact access must be checked on every read/transfer, not merely at reference creation. A reference is not a bearer permission unless explicitly designed as a short-lived scoped capability token.

### 9.3 Federation

A remote artifact reference identifies custody node plus opaque artifact ID, never a local path. Remote retrieval requires authenticated and authorized transfer/read requests. Large artifacts use bounded chunk transfer with integrity verification and resumability where supported. Reuse existing Federation artifact semantics where possible, but converge on one shared descriptor and authorization contract.

## 10. Security, policy and resource governance

### 10.1 Trust boundaries

Treat Process, WASM and remote providers as untrusted inputs. Native/Builtin code is trusted deployment code but must still be policy-governed. Validate all descriptors, inputs, events, outputs, artifacts and error messages at the host boundary.

### 10.2 Permissions

Use existing Ferris/BSH permission and policy systems. Expected permission families may include network access, secret handle access, artifact read/write, workspace read/write and remote invocation. Names must be reconciled with the existing permission catalogue; do not introduce parallel strings that bypass it.

Provider discovery does not grant execution. Every invocation performs authorization against principal, workspace, capability, provider, artifact scope, delegation and policy.

Secrets are delivered through host-managed secret handles or existing secure credential mechanisms. Never place credentials in descriptors, logs, event messages, diagnostics or artifacts.

### 10.3 Resource controls

Define enforceable limits:
- concurrent invocations per provider/extension/workspace;
- request and response byte limits;
- event queue count/bytes;
- artifact size, quota and transfer concurrency;
- execution deadline and maximum job lifetime;
- CPU/memory/runtime resource limits where supported;
- provider/model cost or usage budget when available.

Usage reported by an extension is untrusted telemetry. Host-measured bytes, time and concurrency are authoritative. Vendor cost estimates must be labelled as provider-reported unless independently verified.

### 10.4 Error and observability

Use stable error codes and safe user messages. Keep detailed diagnostics in authorized logs. Include provider ID, generation ID, invocation ID, capability ID, runtime kind, elapsed time and terminal state in trace context. Redact secrets, prompts or binary content according to existing privacy policy.

Provider crashes, malformed events, peer disconnects and extension unload must not corrupt the Agent conversation or catalogue.

## 11. UI and Agent integration

Provider extensions must not directly own BSH UI components. Agent and UI consume capabilities through the existing Capability and artifact APIs.

Minimum UI integration:
- show invocation state and progress for long-running jobs;
- render safe artifact previews using host metadata and approved handlers;
- allow authorized artifact open/download;
- show cancellation availability and honest cancellation state;
- display provider errors without leaking stack traces or credentials;
- keep job state independent from the originating Agent turn where supported.

Agent tool exposure is a projection of eligible capabilities, not the provider registry itself. Large binary content must be passed as ArtifactRef/context handles, not injected as Base64 into the model prompt. Tool descriptions and schemas should remain concise and LLM-friendly.

## 12. Federation integration

Federation must advertise only eligible public capability descriptors through existing signed discovery. Discovery is not permission. Remote invocation requires trusted peer identity, current discovery, explicit policy/grant, deadline and resource limits.

The same invocation/event semantics apply locally and remotely. Remote transport adds correlation, authentication, replay protection, timeout, disconnect and peer-revocation handling. Artifact retrieval uses the shared custody-aware artifact contract.

Do not distribute extension packages or private model configuration to peers as a prerequisite for remote invocation.

## 13. Rollout and migration

### Phase 0 — compatibility and contracts
1. Normalize `capability-provider` in Manifest 2.0.
2. Preserve legacy manifest and `model-provider` behavior.
3. Define descriptor validation and runtime handshake.
4. Add compatibility fixtures for existing manifests and extensions.

### Phase 1 — Rust unary vertical slice
1. Add Ferris SDK handler/contribution API.
2. Implement BSH adapter.
3. Attach provider entries to exact generation-owned leases.
4. Publish through the existing atomic contribution root.
5. Invoke through Capability Workspace.
6. Prove permission enforcement and unload/reload behavior.

### Phase 2 — events and jobs
1. Add backward-compatible event-aware provider invocation.
2. Implement bounded event delivery and terminal guarantees.
3. Observe mid-flight cancellation and deadlines.
4. Add in-memory job status/event/result/cancel API.

### Phase 3 — artifacts
1. Define shared ArtifactRef and output content integration.
2. Implement authorized streaming upload/download.
3. Add validation, quotas, retention, GC and provenance.
4. Integrate safe GUI/TUI preview.

### Phase 4 — external runtimes
1. Add Process protocol and Python SDK.
2. Add TypeScript SDK.
3. Add versioned WASM/WIT interface.
4. Run shared conformance tests across runtimes.

### Phase 5 — Federation
1. Publish eligible descriptors through signed discovery.
2. Resolve and invoke remote providers.
3. Forward events and cancellation.
4. Transfer artifacts with custody authorization.
5. Test stale discovery, peer revocation and remote failures.

Do not start dependent phases until the preceding contract and acceptance tests pass. The first vertical slice should be a simple image-generation provider returning an artifact. Video should be the second integration proving long-running jobs, progress, cancellation and large artifacts.

## 14. Work breakdown

Each story is expected to fit within three working days. If investigation shows a story exceeds that limit, split it before implementation. Do not parallelize changes to the same public contract.

| ID | Story | Priority | Dependency |
|---|---|---:|---|
| FCP-01 | Normalize Manifest 2.0 capability-provider contribution | P0 | — |
| FCP-02 | Define and validate provider/capability descriptor schema | P0 | FCP-01 |
| FCP-03 | Add Ferris SDK capability-handler authoring contract | P0 | FCP-02 |
| FCP-04 | Implement BSH Ferris Capability Adapter | P0 | FCP-03 |
| FCP-05 | Bind provider registrations to exact generation-owned leases and publication snapshot | P0 | FCP-04, catalog contract |
| FCP-06 | Invoke Rust provider through Capability Workspace | P0 | FCP-05 |
| FCP-07 | Add backward-compatible event-aware invocation and bounded event sink | P0 | FCP-06 |
| FCP-08 | Implement in-flight cancellation and deadline propagation | P0 | FCP-07 |
| FCP-09 | Add long-running invocation/job status, events, result and cancel | P1 | FCP-07, FCP-08 |
| FCP-10 | Define shared ArtifactRef and CapabilityOutput integration | P1 | FCP-06 |
| FCP-11 | Implement artifact streaming, authorization, quotas and cleanup | P1 | FCP-10 |
| FCP-12 | Extend Process protocol and Python SDK | P1 | FCP-03, FCP-07, FCP-10 |
| FCP-13 | Add TypeScript SDK for Process/Cordis extensions | P1 | FCP-12 |
| FCP-14 | Extend versioned WASM/WIT capability interface | P1 | FCP-03, FCP-07, FCP-10 |
| FCP-15 | Publish eligible capabilities through Federation discovery | P1 | FCP-05, FCP-10 |
| FCP-16 | Add remote event and cancellation protocol | P1 | FCP-08, FCP-15 |
| FCP-17 | Add federated artifact retrieval and transfer | P1 | FCP-11, FCP-15 |
| FCP-18 | Add cross-runtime conformance and lifecycle regression suite | P1 | FCP-06 through FCP-17 |

## 15. Acceptance criteria

The work is complete only when all applicable criteria pass:

### Compatibility and declaration
1. Existing extensions using `model-provider` load and behave exactly as before.
2. Existing Manifest 2.0 and legacy manifest fixtures remain valid.
3. Manifest 2.0 `capability-provider` survives normalization and activation.
4. Invalid descriptor, undeclared handler, duplicate identity, schema broadening and permission broadening fail before publication.
5. An extension can contribute multiple providers and each provider multiple capabilities without adding RuntimeKinds.

### Discovery, invocation and lifecycle
6. A Rust extension capability is discovered and invoked through the existing Capability Workspace.
7. Two providers can implement the same capability and be selected through normal composition/policy.
8. Provider publication shares one snapshot/revision with other generation contributions.
9. An invocation admitted against generation N remains pinned to N while N+1 is prepared and committed.
10. After commit, new invocations cannot enter N.
11. Revoking N cannot remove N+1 registrations with matching public IDs.
12. Failed candidate activation leaves the old committed generation serving.
13. Runtime process sharing is respected: disposing one RuntimeHandle does not stop a process still used by another handle.

### Events, jobs and cancellation
14. Progress and output events are observable and ordered per invocation.
15. Event queues and payloads are bounded; slow consumers do not stall unrelated invocations.
16. Exactly one terminal outcome is delivered.
17. Mid-flight cancellation reaches the exact provider invocation.
18. Deadline expiry stops local waiting and initiates bounded cancellation/cleanup.
19. Job state and retention semantics are explicit; restart durability is not claimed unless implemented.

### Artifacts and security
20. Large image/video/audio/3D outputs use ArtifactRef rather than Base64 JSON.
21. Artifact upload/download is streamed and integrity-checked.
22. Unauthorized principals cannot read, transfer or delete artifacts.
23. Extensions cannot access artifact storage through unrestricted filesystem paths.
24. Quotas, MIME/format checks, retention and cleanup are tested.
25. Credentials and sensitive content are absent from descriptors, logs and user-facing errors.

### Runtime and Federation
26. Process/Python and Process/TypeScript expose the same semantic contract.
27. WASM access remains host-mediated and bounded.
28. Federation discovery is not treated as invocation permission.
29. Remote cancellation, peer revocation, timeout and artifact retrieval are correlated to the correct invocation and custody node.
30. Provider crash, malformed event, disconnect or unload does not corrupt the Agent conversation or capability catalogue.

## 16. Required test strategy

- **Unit:** contribution normalization, descriptor validation, ID/owner equality, schema bounds, event sequence and terminal-state validator, artifact metadata validation.
- **Contract:** provider trait backward compatibility; default event-aware method for old providers; SDK/host protocol compatibility.
- **Integration:** Rust image provider through Manifest → activation → publication → catalogue → workspace invocation → ArtifactRef → UI preview.
- **Lifecycle:** generation N/N+1 replacement, in-flight pinning, abort, drain timeout, stale cleanup and shared process ownership.
- **Process:** malformed frames, oversized messages, stdout contamination, process crash, timeout and cancellation.
- **WASM:** WIT version negotiation, denied host calls, bounded memory/data and artifact handle authorization.
- **Artifact:** chunk integrity, interrupted/resumed transfer, MIME mismatch, quota, expiry, unauthorized read and garbage collection.
- **Federation:** stale discovery, untrusted peer, missing grant, peer revocation, replay/correlation, remote cancellation and artifact custody.
- **Regression:** existing extension fixtures, model-provider settings, Agent tool registration and current Capability providers.

Tests must assert behavior, not only successful registration or descriptor presence.

## 17. Decisions that must be resolved during implementation

1. Exact normalized Manifest contribution representation: extend legacy projection or retain validated Manifest 2.0 contributions alongside it. Choose one authoritative representation.
2. Exact SDK registration mechanism: activation return value versus contribution sink. It must be generation-owned and consistent with current Ferris lifecycle.
3. Exact event API: stream type, sink ownership, error semantics and compatibility with current async traits.
4. Whether JobId is identical to InvocationId or a separate opaque identifier.
5. Existing ArtifactRef/Federation types to converge on, including custody and authorization semantics.
6. Exact permission names and quota APIs from the current policy catalogue.
7. Whether Process and WASM protocol changes require negotiated minor versions or new WIT worlds.
8. The current publication-root integration point for the Capability catalogue projection.

These decisions must be recorded in focused ADRs or in this RFC before the relevant implementation story merges. Do not resolve them by adding parallel registries or bypass paths.

## 18. Definition of done

- Design decisions above are resolved and documented.
- All FCP stories have implementation and tests.
- Compatibility suite passes for existing extensions and model-provider behavior.
- Security, lifecycle, artifact and Federation acceptance criteria pass.
- Documentation includes extension-author quickstarts for Rust, Python, TypeScript and WASM.
- No modality-specific runtime or parallel provider registry has been introduced.
- The implementation report identifies any deferred criteria explicitly; deferred work must not be represented as supported.
