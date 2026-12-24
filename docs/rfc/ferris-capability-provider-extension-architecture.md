# Ferris Capability Provider Extension Architecture

- **Status:** Proposed
- **Date:** 2026-12-24
- **Scope:** Ferris Core, Ferris Runtime adapters, Ferris SDK, BSH extension host, Capability System, Federation
- **Baseline:** `main` at `a30111078bfbcd7bf3fdad61b249c8b198ce0926`
- **Related:** [Ferris Contribution Catalog and Atomic Publication](ferris-contribution-catalog.md), [Ferris Generation Lifecycle Contract](../ferris-generation-lifecycle-contract.md), [Model Capability Discovery](../model-capabilities.md)

## 1. Summary

This RFC defines how an installed Ferris extension can contribute executable capabilities to BSH's existing Capability System. The first use case is non-LLM model integration (image, video, audio, vision, embedding and 3D models), but the contract is intentionally modality-neutral.

The design reuses:

- Ferris package discovery, manifest validation, runtime resolution and activation;
- the existing `capability::CapabilityProvider`, `CapabilityDescriptor`, `Catalogue`, `Assembly` and `WorkspaceRuntime`;
- Ferris `Generation` / `GenerationRequestLease` and contribution lease ownership;
- the existing Federation discovery, remote-provider and authenticated invocation path.

It adds a BSH-side **Ferris Capability Adapter** and a first-class Ferris contribution kind for capability providers. It does not add a separate Model Runtime, a new Ferris runtime kind per modality, or a second capability registry.

The main compatibility rule is that the existing `model-provider` contribution remains a legacy LLM/provider-configuration surface. It is not silently redefined as an executable provider for arbitrary modalities.

## 2. Goals

1. Let an extension contribute one or more executable capabilities.
2. Reuse the existing Capability System for discovery, descriptors, policy, composition, invocation and remote binding.
3. Support short request/response operations and long-running jobs.
4. Define progress, partial output, cancellation, deadlines and terminal outcomes.
5. Bind every provider registration and in-flight invocation to the exact Ferris activation generation that owns it.
6. Exchange large binary outputs as host-managed artifacts rather than base64 JSON payloads.
7. Support Rust, Python, JavaScript and WASM extension authors through the existing runtime families and one semantic contract.
8. Allow Federation to advertise and invoke eligible capabilities on trusted peers without distributing extension packages.
9. Preserve existing extension manifests and existing capability-provider implementations wherever possible.

## 3. Non-goals

- Defining model-specific inference APIs for every framework or vendor.
- Making LLM chat completion the universal model interface.
- Making Python, Node, WASM or any particular inference engine a mandatory dependency of BSH Core.
- Moving GPU scheduling, model weights or vendor SDKs into `ferris-core`.
- Publishing extension implementation details, secrets or private model configuration to peers.
- Treating an artifact URI as an unrestricted filesystem path.
- Making a distributed transaction across nodes for extension activation.
- Replacing the existing contribution-catalog publication work or generation lifecycle contract.

## 4. Source-grounded current-state review

The following observations are from the baseline commit above. They distinguish implemented contracts from proposed integration work.

### 4.1 Ferris already has the package and lifecycle foundation

- `ferris-core::ContributionKind` includes `ModelProvider`; the legacy manifest declares `contributes.model_providers`. The declarative runtime resolves these to `providers/models/<id>.json`.
- Manifest 2.0 represents contributions as generic `ContributionSpecV2 { kind, id, payload }`, but `ManifestV2::into_legacy` currently accepts only its enumerated contribution kinds. An unknown kind returns a manifest error.
- `ferris-sdk::ContributionSpec` has a `model_provider()` builder, but no capability-provider builder.
- `ferris-sdk::Extension` exposes `start`, generic `invoke` and `shutdown`; this is a usable author-facing extension seam, but it does not yet expose a typed capability-provider SDK.
- Ferris runtime adapters include Builtin, Declarative, Process, MCP, Extism, WASM Component, Cordis and VS Code. A new model modality does not require a new runtime kind.

Relevant source:
- [Ferris contribution kinds](../../crates/ferris-core/src/types.rs)
- [Legacy manifest contributions](../../crates/ferris-core/src/manifest.rs)
- [Manifest 2.0 conversion](../../crates/ferris-core/src/manifest_v2.rs)
- [Declarative contribution loading](../../crates/ferris-runtime/src/declarative.rs)
- [SDK contribution builders](../../crates/ferris-sdk/src/contribution.rs)
- [SDK extension trait](../../crates/ferris-sdk/src/runtime.rs)

### 4.2 The current model-provider surface is configuration, not a general executable capability

The BSH extension host's `model_provider_surfaces()` reads each applied extension's `providers/models/<id>.json` and deserializes it as `crate::settings::global::Provider`. It keys the result as `ext.<extension-id>.<contribution-id>`. The host's `provider_descriptors()` also reports model, agent and preset descriptor JSON for inventory/diagnostics.

This is useful compatibility behavior for configured model endpoints. It does not implement arbitrary typed model operations, long-running model jobs, artifact output, or a bridge into `capability::CapabilityProvider`.

Relevant source:
- [BSH model provider surfaces and descriptors](../../crates/bsh/src/extension/host.rs)

### 4.3 The Capability System is the correct execution authority

The existing `capability::CapabilityProvider` already defines provider identity/kind, descriptor discovery, activation/deactivation, invocation, cancellation and health. `CapabilityDescriptor` already carries JSON input schema, output content types/schema, permissions, side effects, risk, invocation limits and a `FeatureSet` for streaming, cancellation and progress.

`WorkspaceRuntime` already resolves a capability to a provider, enforces workspace identity, concurrency admission and deadlines, and invokes the selected provider. `Assembly` and `Composition` already model local/remote bindings and trusted-peer selection.

Relevant source:
- [Capability provider contract](../../crates/capability/src/provider.rs)
- [Capability descriptor and feature flags](../../crates/capability/src/descriptor.rs)
- [Workspace invocation](../../crates/capability/src/workspace.rs)
- [Capability composition](../../crates/capability/src/composition.rs)
- [Capability assembly](../../crates/capability/src/assembly.rs)

### 4.4 The declared execution features exceed the current invocation transport

There are important contract gaps:

- `FeatureSet` declares `streaming`, `cancellation` and `progress`.
- `CapabilityProvider` has `invoke()` and `cancel(invocation_id)`, but no event sink or streaming invocation method.
- `InvocationContext` carries a cancellation token and deadline. `WorkspaceRuntime::invoke_operation()` checks cancellation before dispatch and wraps the provider future in a deadline timeout, but it does not currently race the provider call against mid-flight token cancellation or route cancellation to `CapabilityProvider::cancel()`.
- Ferris's generic Runtime has `call_tool_progress()` for tool calls, but this is not the same as a modality-neutral capability event contract.
- Ferris's current WIT extension interface exports tools, tool calls, commands and panels. Its host interface has a scalar progress callback, not capability discovery/invocation or artifact streaming.

The RFC therefore treats streaming, progress and cancellation as contract completion, not as already end-to-end implemented behavior.

Relevant source:
- [Capability provider contract](../../crates/capability/src/provider.rs)
- [Invocation context](../../crates/capability/src/context.rs)
- [Workspace invocation lifecycle](../../crates/capability/src/workspace.rs)
- [Ferris runtime contract](../../crates/ferris-runtime/src/contract.rs)
- [Current WIT contract](../../crates/bsh/wit/extension.wit)

### 4.5 Existing content types are insufficient for large generated assets

`CapabilityContent` currently has Text, Json, File and Image variants. File and Image carry base64 data inline. That is acceptable for small payloads but is not an appropriate default for generated video, 3D scenes, point clouds or large image sequences.

Federation already has an `ArtifactRef` in collaboration task outcomes, and an artifact cleanup protocol/store. Those are useful foundations, but they are not yet a single artifact contract shared by local Capability outputs, Ferris providers and Federation transfer.

Relevant source:
- [Capability content and output](../../crates/capability/src/provider.rs)
- [Federated artifact references](../../crates/federation/src/collaboration.rs)
- [Federated artifact cleanup](../../crates/federation/src/artifacts.rs)

### 4.6 Generation identity exists, but model-provider publication must join it

Ferris `Generation` provides a unique `GenerationId`, admission closure/revocation and RAII `GenerationRequestLease` pins. `ExtensionManager::build_activation()` creates one generation and passes it to `ContributionSink::apply_generation()`. BSH's extension host already keeps activation-owned contribution leases and revokes in-flight tool calls during unload.

However, the current model-provider surface is derived by scanning applied extension descriptors; it is not a generation-pinned executable CapabilityProvider registration. Also, `ExtensionManager::reload()` currently shuts down a changed old activation before successfully building its replacement. Failure-atomic replacement is already addressed by the related contribution-catalog and generation-lifecycle proposals; this RFC depends on those contracts rather than redefining them.

Relevant source:
- [Ferris manager activation and reload](../../crates/ferris-core/src/manager.rs)
- [Generation admission and request pins](../../crates/ferris-core/src/generation.rs)
- [BSH extension contribution leases](../../crates/bsh/src/extension/agent.rs)
- [BSH contribution sink and runtime resolver](../../crates/bsh/src/extension/framework.rs)
- [Atomic contribution publication proposal](ferris-contribution-catalog.md)
- [Generation lifecycle contract](../ferris-generation-lifecycle-contract.md)

### 4.7 Federation already has the right remote-provider shape

Federation has signed `DiscoveryRecord`s containing public capability descriptors, with signature verification, expiry, clock-skew and stale-publication checks. The current discovery TTL is five minutes. `RemoteCapabilityProvider` implements the existing `CapabilityProvider` and forwards invocation through `FederationNode::invoke_scoped()`. Capability composition supports local and remote bindings, and assembly requires trusted peers before considering remote providers.

The remote provider currently forwards final invocation output and does not override the default no-op cancellation method. The new event and artifact contracts must be carried through Federation explicitly.

Relevant source:
- [Signed capability discovery](../../crates/federation/src/discovery.rs)
- [Remote capability provider](../../crates/federation/src/provider.rs)
- [Remote provider integration tests](../../crates/federation/tests/remote_provider.rs)
- [Federation transport contract](../../crates/capability/src/transport.rs)
- [Federated artifact references](../../crates/federation/src/collaboration.rs)

## 5. Architecture

### 5.1 Ownership boundaries

| Component | Responsibility |
|---|---|
| Ferris Core | Package identity, manifest contribution declaration, activation generation and lifecycle |
| Ferris Runtime | Adapt native/process/WASM/MCP/Cordis extension execution to the host-neutral runtime seam |
| Ferris SDK | Author-facing capability declaration and handler API |
| BSH Ferris Capability Adapter | Turn one activated Ferris generation into a `CapabilityProvider` |
| Capability System | Descriptor validation, policy, catalogue, assembly, composition, workspace invocation and budgets |
| Artifact service | Store, authorize, stream, retain and collect large binary artifacts |
| Federation | Publish eligible descriptors, resolve remote bindings, transport invocation/events and authorize artifact access |
| Agent / GUI / TUI / API | Consume capability descriptions and execution events; do not call vendor SDKs directly |

The adapter belongs in the BSH integration layer (near `crates/bsh/src/extension`), not in `ferris-core`. Ferris Core must not depend on the Capability System, BSH Agent, GPUI, model vendors or modality-specific crates.

### 5.2 Provider identity and capability identity

Keep these identities distinct:

- **ExtensionId:** stable package identity, independent of host and activation.
- **ExtensionInstanceId:** one activation scope for an ExtensionId (for example, one host/workspace/session instance). Multiple instances may exist when the platform explicitly supports multiple scopes.
- **GenerationId:** one immutable activation attempt belonging to exactly one ExtensionInstanceId. It is never reused after failure, disposal, restart or retry.
- **ContributionOwner:** exact generation-scoped owner token; revocation compares this owner and never only an ExtensionId or public contribution ID.
- **ProviderId:** stable provider identity within an ExtensionInstanceId namespace. It must not encode GenerationId as its stable public identity; the exact GenerationId remains private ownership/admission metadata.

The ownership hierarchy is ExtensionId -> ExtensionInstanceId -> GenerationId -> ContributionOwner -> ProviderId -> CapabilityId -> InvocationId. RuntimeProcessId remains a separate shared-process identity and must not be confused with ExtensionInstanceId or GenerationId.
- **CapabilityId:** the stable operation identity understood by the Capability System, e.g. `ai.video.generate`.
- **ModelId:** a model offered by a provider, e.g. `vendor/video-model-v2`; it is an input/selection attribute, not a new capability ID.
- **InvocationId:** one execution attempt.
- **ArtifactId:** one immutable stored output/input object.

One extension may expose multiple providers or capabilities. Multiple extensions may implement the same capability ID, subject to the Capability System's existing uniqueness and binding rules. A provider may expose multiple model IDs for one capability.

### 5.3 Extension contribution declaration

Add a new contribution kind named `capability-provider`.

For Manifest 2.0:

```toml
[[contribution]]
kind = "capability-provider"
id = "video"

[contribution.payload]
descriptor = "providers/capabilities/video.json"
```

The descriptor path is package-relative and resolved with the same containment rules used for other declarative contribution files.

Example descriptor (illustrative schema; exact Rust types are implementation work):

```json
{
  "schema_version": 1,
  "provider": {
    "id": "video",
    "display_name": "Example Video Provider"
  },
  "capabilities": [
    {
      "id": "ai.video.generate",
      "version": "1.0.0",
      "kind": "generation",
      "display_name": "Generate video",
      "description": "Generate a video from a text prompt.",
      "input_schema": {
        "type": "object",
        "properties": {
          "model": { "type": "string" },
          "prompt": { "type": "string" },
          "duration_seconds": { "type": "number", "minimum": 1 }
        },
        "required": ["model", "prompt"]
      },
      "output": {
        "content_types": ["application/vnd.bsh.artifact-ref+json"]
      },
      "permissions": ["network", "artifact.write"],
      "side_effects": ["network", "spend", "extension"],
      "risk": "medium",
      "limits": {
        "timeout_ms": 900000,
        "max_input_bytes": 1048576,
        "max_output_bytes": 10737418240,
        "max_concurrency": 2
      },
      "supports": {
        "streaming": false,
        "cancellation": true,
        "progress": true
      },
      "visibility": "public"
    }
  ]
}
```

The descriptor maps to the existing `CapabilityDescriptor`; it does not invent a second runtime descriptor model. Any field already represented by `CapabilityDescriptor` must be mapped to that field. Provider-specific metadata (model list, endpoint family, authentication reference, hardware constraints) remains extension-owned and must not be added to the public capability descriptor unless it is needed for capability resolution.

#### Manifest compatibility requirement

Manifest 2.0 currently converts into the internal legacy `Manifest`, and unknown contribution kinds fail conversion. Therefore implementation MUST preserve the new contribution through the normalization path. The preferred options are:

1. Add `capability_providers` to the normalized contribution model and legacy `ContributesSpec`, with an optional legacy manifest declaration for parity; or
2. Refactor activation/declarative loading to retain the validated Manifest 2.0 contribution list alongside the legacy compatibility projection.

Do not parse the raw manifest independently in multiple host subsystems. One validated normalized representation must be authoritative.

Keep `model-provider` and `providers/models/<id>.json` unchanged for backward compatibility. Do not reinterpret existing `settings::global::Provider` JSON as a generic executable capability descriptor.

### 5.4 Descriptor validation

Validation occurs before publication and has two layers.

**Package-time validation (no extension code execution):**

- Contribution kind is recognized and contribution ID is valid.
- Descriptor path is relative, contained in the package root, exists, is a regular file and is within a bounded size.
- JSON parses with unknown fields rejected for versioned schemas.
- Provider and capability IDs are unique within the package.
- Capability IDs, semantic versions and capability kinds parse successfully.
- Input and output JSON Schemas are structurally valid and bounded.
- Output content types are syntactically valid media types.
- Declared feature flags are supported by the selected extension runtime protocol.
- Limits are finite, non-zero where required, and within host policy ceilings.
- Permissions and side effects are known host vocabulary entries; extensions cannot mint new permission scopes.
- Visibility is explicit or defaults to `granted`; public visibility requires host policy approval.
- The descriptor cannot declare a capability the package does not have permission to execute (e.g. network or artifact write).

**Activation-time validation (runtime-backed):**

- The activated extension reports the same provider/capability IDs and compatible descriptor versions as the package declaration.
- Runtime-reported schemas and features cannot silently broaden the package declaration.
- Any runtime capability not declared in the manifest is rejected.
- Duplicate capability registrations and conflicts with the active catalogue fail preparation; no partial registration.
- A health/readiness check may mark the provider degraded/unavailable but must not alter the declared contract.

The package descriptor is the authority for what the extension is allowed to offer. Runtime discovery may refine availability and model inventory, but cannot widen permissions, limits or public visibility.

### 5.5 Ferris Capability Adapter and generation ownership

Introduce a BSH-side adapter conceptually equivalent to:

```rust
struct FerrisCapabilityProvider {
    provider_id: ProviderId,
    extension_id: ExtensionId,
    generation: Generation,
    runtime: Arc<dyn ferris_runtime::Runtime>,
    descriptors: Arc<[CapabilityDescriptor]>,
    active_calls: InvocationTable,
}
```

This is illustrative, not a required concrete layout.

The adapter implements the existing `capability::CapabilityProvider` and is prepared as part of the owning `PreparedBshContributions` candidate. Its registration is not published independently of the Ferris generation or other BSH contributions.

- `id()`: return the stable ProviderId scoped by ExtensionInstanceId.
- `kind()`: return `ProviderKind::Ferris`.
- `describe()`: return the validated, generation-owned descriptors.
- `activate()/deactivate()`: manage only provider-local resources within a clearly defined ownership scope; they MUST NOT start, stop or dispose the Ferris Generation or its RuntimeHandle.
- `invoke()`: acquire a `GenerationRequestLease`, validate the capability and operation, create a Ferris invocation context, dispatch to the owning runtime and hold the lease until terminal completion.
- `cancel()`: resolve the invocation to its exact generation/runtime handle and forward cancellation to that invocation, not to the whole extension process.
- `health()`: combine runtime health and provider-specific readiness without exposing secrets.

The BSH contribution sink attaches a provider-registration lease to the exact ContributionOwner (ExtensionInstanceId + GenerationId). The lease owns the catalogue projection token and any provider-specific cleanup handles. Unload revokes that exact generation's registration; it must never remove a newer generation's registration by matching only ExtensionId or CapabilityId.

**Publication authority:** the provider entry MUST be included in the same immutable `PublishedContributionSnapshot`/catalog revision that publishes the generation's Agent, command, panel and other Ferris contributions. Prepare constructs and validates the provider entry privately. Commit publishes all projections through the existing single publication root and one pointer swap. Abort discards only candidate-owned entries. Do not independently mutate `capability::Catalogue` before or after that swap, and do not introduce a second provider registry with its own visibility or retirement authority. The Capability Catalogue/Assembly/Workspace APIs remain the semantic discovery and execution interfaces, but their BSH-facing view must be derived from the same published snapshot/revision.

The request view that selects a capability MUST pin that same snapshot revision and acquire the exact `GenerationRequestLease` before dispatch. Provider lookup followed by a second unpinned generation lookup is forbidden.

**Request admission sequence:**

1. Resolve the provider from the committed Capability catalogue snapshot.
2. Acquire the generation request pin while holding the publication synchronization required by the contribution-catalog contract.
3. Reject if the generation is closed or revoked.
4. Resolve and authorize the capability using the normal Capability System path.
5. Dispatch without holding catalogue/host locks.
6. Retain the generation pin until the invocation reaches a terminal state and all event/artifact callbacks have stopped.
7. Drop the pin.

**Replacement sequence:**

1. Build and activate a candidate generation privately.
2. Validate its capability descriptors and provider health.
3. Stage provider registrations in the candidate catalogue.
4. Commit the new catalogue/generation authority atomically.
5. Close admission to the old generation.
6. Let already-admitted invocations drain until a configured grace deadline.
7. Cancel remaining work according to policy, revoke old registrations and shut down the old runtime handle.
8. Record cleanup failures for retry/diagnostics.

This RFC depends on the prepare/commit/abort and generation-owned publication invariants in the related Ferris RFCs. The current `ExtensionManager::reload()` implementation is not itself failure-atomic for replacement and must not be treated as satisfying this sequence.

### 5.6 Invocation, jobs and lifecycle

The public Capability invocation remains modality-neutral. It must not contain chat-completion fields or assume token output.

A capability invocation has:

- `InvocationId`;
- `CapabilityId` and optional operation;
- typed JSON input validated against the descriptor;
- `InvocationContext` (principal, workspace, task/turn, deadline, cancellation, trace, delegation and policy decision);
- selected provider and generation (host-side metadata);
- event stream;
- terminal `CapabilityOutput` or structured error.

Define the terminal lifecycle:

```text
Accepted -> Queued -> Preparing -> Running
                              |       |
                              |       +-> Streaming / Progress (zero or more)
                              |       |
                              +-------> Failed
                                      Completed
                                      Cancelled
                                      TimedOut
```

The exact status names may be aligned with the existing task/event vocabulary during implementation. A provider may skip states; it must emit exactly one terminal outcome.

Support three execution behaviors:

1. **Unary:** one request, one final result. Appropriate for embeddings, classification and short transformations.
2. **Streaming:** events and partial output are emitted while the invocation remains active. Appropriate for token/audio/frame/preview streams where the capability contract explicitly declares streaming.
3. **Long-running job:** the invocation is accepted and returns a job handle; progress/status/results can be observed independently of the originating Agent turn. Appropriate for video generation, 3D reconstruction and batch processing.

A long-running job is still an invocation owned by a provider generation. A conversation ending does not implicitly cancel it unless the caller's cancellation policy says so.

#### Event contract

Add a typed event contract to the Capability System, separate from `CapabilityOutput`:

- `Started`
- `Progress { fraction?, completed?, total?, unit?, message? }`
- `OutputChunk { sequence, content }`
- `ArtifactAvailable { artifact }`
- `Warning { code, message }`
- terminal `Completed { output }`, `Failed { error }`, `Cancelled`, or `TimedOut`

Events must include invocation ID, monotonically increasing sequence number and trace/correlation context. Progress is advisory and must not be treated as a result. Output chunks must declare content type and be bounded. The final result is authoritative.

Add a backward-compatible default provider method (name illustrative), e.g. `invoke_with_events(call, event_sink)`, whose default implementation calls existing `invoke()` and emits only the final result. Existing providers therefore remain valid and need not claim streaming/progress support.

#### Cancellation and deadlines

- The caller's `CancelToken` is authoritative for local cancellation.
- Workspace dispatch must observe cancellation while the provider future is running, not only before dispatch.
- On cancellation or deadline expiry, the dispatcher invokes provider `cancel(invocation_id)` exactly once (idempotently), stops accepting events, waits for bounded cleanup, then returns a terminal outcome.
- Provider cancellation must target one invocation. Ferris runtime-wide `cancel()` is not a substitute because it may stop unrelated calls sharing the process.
- Cancellation is best-effort for remote/cloud inference; report whether cancellation was accepted, not whether a vendor has definitely stopped billing or computation.
- A provider that cannot cancel must declare `supports.cancellation = false`; the host still stops waiting at its deadline and applies output/side-effect policy.

#### Backpressure and reliability

- Event delivery uses bounded channels.
- Progress events may be coalesced or dropped under pressure; terminal events may not be dropped.
- Output chunks and artifact references are not silently dropped. If the consumer disconnects, behavior is policy-defined: continue job, cancel job, or retain output for later retrieval.
- Sequence gaps are detectable. Consumers can resume/reconcile job state from the job handle.
- Retries require an idempotency key for operations with external side effects or metered execution. Do not automatically retry generation requests without an idempotency contract.
- Provider errors are normalized to existing `CapabilityError` classes; vendor details are sanitized before they reach Agent context.

### 5.7 Artifact exchange

Add a host-owned artifact contract to the Capability System. It should be a small shared contract independent of Ferris and Federation crates, so both can use it without circular dependencies.

An artifact reference contains at least:

- opaque ArtifactId;
- media type and optional format;
- byte size when known;
- cryptographic digest (SHA-256 or stronger approved algorithm);
- display name;
- retention/expiry metadata;
- storage/custody reference that is opaque to extensions and scoped to authorization.

Do not expose an absolute local path as the public artifact identity. A URI, if used, is an opaque host-issued reference and must be resolved through the Artifact service.

Extend `CapabilityContent` with an artifact-reference variant. Keep inline File/Image for small bounded payloads and compatibility, but enforce a small host-defined inline limit. Large video, 3D, point-cloud, audio and image-sequence outputs must use artifacts.

The Artifact service must provide:

- streaming upload and download (no whole-file buffering);
- maximum size and quota enforcement;
- content hash verification;
- MIME/format validation independent of filename;
- access control based on principal, workspace, invocation and delegation;
- retention and garbage collection;
- provenance linking input artifacts, output artifacts, provider, model and invocation;
- safe preview metadata without requiring the UI to parse untrusted binary content.

Extension APIs receive authorized read/write handles or upload/download streams. They do not receive unrestricted storage-root paths.

For Federation, a remote artifact reference identifies its custody node and opaque artifact ID, not a local path. Access requires an authenticated, authorized transfer/read request. Large artifacts use chunked transfer with integrity verification and resumable transfer where supported. Reuse the existing federated `ArtifactRef` semantics where practical, but converge on one shared artifact descriptor rather than maintaining incompatible local and federation-only structures. Existing artifact cleanup is not a substitute for transfer/read authorization.

### 5.8 Rust, Python, JavaScript and WASM authoring

All language bindings implement the same semantic contract and manifest schema. They do not each invent a separate model-provider protocol.

| Authoring environment | Existing route | Required capability-provider support |
|---|---|---|
| Rust | `ferris-sdk::Extension` and native/Builtin runtime | Typed `CapabilityHandler`/provider SDK, descriptor builder, event sink and artifact handles |
| Python | Existing Process extension pattern (JSON-RPC) | Python helper package wrapping capability discovery, invoke, event and artifact protocol |
| JavaScript/TypeScript | Existing Cordis/Node and Process extension routes | Typed JS/TS SDK with the same wire messages and artifact stream helpers |
| WASM Component | Existing WASM Component runtime and WIT world | Versioned WIT capability interfaces, bounded event/progress and host-mediated artifact access |

The extension execution mode is an implementation detail from the consumer's perspective.

#### Rust SDK

Provide typed helpers for:
- declaring descriptors;
- registering handlers by CapabilityId;
- decoding validated inputs into Rust types;
- emitting progress/output/artifact events;
- observing cancellation/deadlines;
- reading/writing artifacts through host handles.

Do not require extension authors to implement Ferris lifecycle or BSH CapabilityProvider directly.

#### Python and JavaScript

Use the existing external-process boundary rather than embedding Python/Node in Ferris Core. Define versioned JSON-RPC messages for:
- `capabilities/list`;
- `capabilities/invoke`;
- `capabilities/cancel`;
- `capabilities/events` (or an equivalent correlated notification stream);
- `artifacts/put` and `artifacts/get` via chunked binary framing.

The process host authenticates the extension process, binds every message to the owning extension generation, applies manifest permissions, validates every payload and enforces size/time/concurrency limits. The Python and TypeScript SDKs are convenience wrappers over this protocol.

#### WASM

Extend the current WIT contract through a versioned capability interface. Do not add one WIT function for each modality. The host provides capability invocation context, cancellation, bounded event emission and artifact handles. The component never receives a host filesystem path or unrestricted network access.

The current WIT extension interface is tool-centric and has only scalar progress. A backward-compatible WIT world/interface version is required; do not silently change the existing exported interface in a way that breaks deployed components.

### 5.9 Federation discovery and invocation

Federation advertises **capabilities**, not extension packages.

1. A node activates its local Ferris extension and registers its descriptors in the local Capability catalogue through the Ferris adapter.
2. The node's existing signed `DiscoveryRecord` includes eligible public descriptors. Private/granted descriptors remain undiscoverable until the applicable grant/authorization path permits them.
3. A peer verifies signature, freshness, expiry, protocol/schema compatibility and trust before accepting descriptors.
4. The peer builds/updates its `PeerCatalogue`.
5. Existing `Assembly` selects a local or remote binding according to version requirement, remote policy, peer preference/exclusion, health and grants.
6. For a remote binding, existing `RemoteCapabilityProvider` forwards the invocation to the selected node's `FederationNode`.
7. The receiving node re-checks peer trust, grant, capability policy, workspace/task scope, descriptor version, quota and deadline, then dispatches to its local Ferris provider.
8. Results, events and artifact references return through the authenticated federation channel.

A discovery record is a signed advertisement, not an authorization grant. A descriptor being visible never grants permission to invoke it.

Extend the federation envelope/protocol with correlated invocation events and per-invocation cancellation. Preserve invocation ID, idempotency key, absolute deadline, trace context and delegation provenance across hops. Do not restart a relative timeout at each node. Remote cancellation must map to the remote invocation ID and be idempotent.

The existing `RemoteCapabilityProvider` must implement cancellation forwarding. It must not report `Available` solely because a provider object exists; health should reflect peer/session and discovery freshness, while still treating a successful health check as no guarantee of future invocation success.

Artifact access is separately authorized. A peer may return a remote artifact reference, but the caller must not infer that it can read the bytes. The custody node enforces artifact grants and transfer limits.

### 5.10 Security and resource governance

The extension manifest is not a permission grant by itself. The host applies the extension trust level, reader/user grants, provider descriptor permissions and Capability policy before every invocation.

Required controls:

- No secrets in descriptors, discovery records, logs, events or Agent-visible errors.
- Provider credentials are resolved from host-managed secret handles; descriptors contain references, never secret values.
- Network destinations are constrained by manifest permissions and host egress policy.
- Artifact reads/writes are scoped to invocation/workspace/delegation.
- Input, output, event, artifact, concurrency, CPU, memory, wall-clock and queue limits are enforced by the host.
- Expensive/metered operations declare side effects and require explicit policy/approval where configured.
- Public discovery exposes only reviewed public metadata.
- Process/WASM boundaries validate message sizes and schema; native extensions are trusted code and must be clearly identified as such.
- Extension failure or malformed events cannot corrupt the Agent turn or Capability catalogue.
- Logs carry extension ID, generation ID, provider ID, capability ID and invocation ID, but redact prompt data, artifact contents and credentials by default.

## 6. Proposed API shape

The following is conceptual. Final signatures must follow the existing crate's async traits, error types, ownership and object-safety constraints.

### 6.1 Provider event surface

```rust
pub enum CapabilityEvent {
    Progress(ProgressUpdate),
    OutputChunk(ContentChunk),
    ArtifactAvailable(ArtifactRef),
    Warning(ProviderWarning),
}

#[async_trait]
pub trait CapabilityProvider: Send + Sync {
    async fn invoke_with_events(
        &self,
        call: CapabilityCall<'_>,
        events: CapabilityEventSink,
    ) -> Result<CapabilityOutput, CapabilityError> {
        self.invoke(call).await
    }
}
```

The existing required `invoke()` remains for compatibility. A default method lets existing providers continue to work. A later major-version decision may consolidate the API after all providers migrate.

### 6.2 Ferris SDK authoring surface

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
        invocation: InvocationId,
    ) -> Result<(), ExtensionCapabilityError>;
}
```

An extension returns capability-handler contributions from its start/activation path. The Ferris adapter binds them to the activation generation. The author-facing SDK must not expose internal BSH host objects.

### 6.3 Long-running job handle

A job handle is an opaque reference to an invocation, not a second provider identity. The host exposes:
- `get_status(invocation_id)`;
- `subscribe_events(invocation_id, after_sequence)`;
- `get_result(invocation_id)`;
- `cancel(invocation_id)`.

The first implementation may keep job state in memory with bounded retention. Durable restart recovery is a separate capability and must be explicitly advertised; do not promise job survival across host restart unless the provider and job store both support it.

## 7. Migration and rollout

### Phase 0 — contract and compatibility

1. Add the normalized `capability-provider` contribution kind without changing existing `model-provider`.
2. Preserve Manifest 2.0 contributions through the legacy/normalized manifest path.
3. Add descriptor parsing and static validation.
4. Add tests for old manifests and existing model-provider examples.

### Phase 1 — local unary Rust provider

1. Add the Ferris Capability Adapter.
2. Attach its registration lease to the exact activation generation.
3. Register descriptors in the existing Capability catalogue.
4. Invoke a Rust extension capability through `WorkspaceRuntime`.
5. Verify permission checks, generation pinning and unload revocation.

### Phase 2 — execution events and cancellation

1. Add backward-compatible event-aware invocation to CapabilityProvider.
2. Make WorkspaceRuntime observe mid-flight cancellation and deadline expiry.
3. Forward cancellation to the exact provider invocation.
4. Add bounded event channels and terminal-event guarantees.
5. Add a long-running job handle and status retrieval.

### Phase 3 — artifacts

1. Add shared ArtifactId/ArtifactRef contract and Artifact service.
2. Add artifact content to CapabilityOutput.
3. Add streaming upload/download and integrity validation.
4. Add lifecycle cleanup and provenance.
5. Integrate GUI preview through host-approved artifact handlers.

### Phase 4 — external runtimes

1. Extend Process protocol and provide Python SDK.
2. Provide TypeScript SDK using Process/Cordis routes.
3. Extend WASM WIT in a versioned, backward-compatible manner.
4. Add conformance tests shared across all language SDKs.

### Phase 5 — Federation

1. Publish eligible Ferris capability descriptors in existing signed discovery records.
2. Resolve remote capabilities using existing assembly/composition.
3. Forward invocation events and cancellation.
4. Add authenticated artifact retrieval/transfer.
5. Test peer revocation, stale discovery, provider generation replacement and remote timeout.

## 8. Acceptance criteria

The implementation is complete only when these scenarios pass:

1. An existing extension using `model-provider` continues to load and appears in the same model settings surface.
2. A Manifest 2.0 extension declares `capability-provider`; the contribution survives validation and normalization.
3. An extension can contribute two different capabilities without adding new Ferris RuntimeKind values.
4. Two independent extensions can implement the same capability contract and be selected through normal Capability composition.
5. A Rust extension can be invoked through the existing Capability Workspace without Agent-specific coupling.
6. A Process/Python or Process/TypeScript extension can expose the same descriptor and invocation semantics.
7. A WASM extension can expose the supported capability interface without gaining unrestricted filesystem or network access.
8. Invalid descriptors, undeclared runtime capabilities, schema broadening and duplicate registrations fail before publication.
9. Progress events are observable; event backpressure is bounded; exactly one terminal event is delivered.
10. Cancellation during execution reaches the provider invocation, not merely the caller future.
11. Deadline expiry stops waiting and triggers bounded provider cancellation/cleanup.
12. A video/3D-sized output is returned as an ArtifactRef, not base64-encoded inside JSON.
13. Artifact access is denied to principals without the corresponding grant.
14. An invocation admitted against generation N remains pinned to N while generation N+1 is prepared and committed.
15. After commit, new invocations cannot enter generation N; revoking N cannot remove N+1 registrations.
16. A failed candidate activation leaves the old committed generation serving, in accordance with the atomic publication contract.
17. A trusted peer can discover and invoke a public Ferris capability through existing Federation composition.
18. An untrusted peer, expired/stale discovery record or missing grant cannot invoke the capability.
19. Remote cancellation and artifact retrieval are correlated to the correct invocation and custody node.
20. Provider crash, malformed event, peer disconnect or extension unload does not corrupt the Agent conversation or the Capability catalogue.

## 9. Work breakdown

Each story is scoped to no more than three working days. Dependencies are intentional; do not parallelize work that changes the same public contract before the contract is agreed.

| Story | Deliverable | Priority |
|---|---|---|
| FCP-01 | Normalize Manifest 2.0 capability-provider contributions without breaking legacy manifests | P0 |
| FCP-02 | Define and validate capability-provider descriptor schema | P0 |
| FCP-03 | Add Ferris SDK capability-handler authoring contract | P0 |
| FCP-04 | Implement BSH Ferris Capability Adapter | P0 |
| FCP-05 | Attach provider registrations to Ferris generation-scoped leases | P0 |
| FCP-06 | Implement local unary invocation through Capability Workspace | P0 |
| FCP-07 | Add event-aware invocation and bounded event sink | P0 |
| FCP-08 | Implement in-flight cancellation and deadline propagation | P0 |
| FCP-09 | Add long-running invocation/job status contract | P1 |
| FCP-10 | Define shared artifact reference and output content variant | P1 |
| FCP-11 | Implement artifact streaming, authorization and cleanup | P1 |
| FCP-12 | Extend Process protocol and Python SDK | P1 |
| FCP-13 | Add TypeScript SDK for Process/Cordis extensions | P1 |
| FCP-14 | Extend versioned WASM/WIT capability interface | P1 |
| FCP-15 | Publish Ferris capability descriptors through Federation discovery | P1 |
| FCP-16 | Add remote event/cancellation protocol | P1 |
| FCP-17 | Add federated artifact retrieval and transfer | P1 |
| FCP-18 | Add cross-runtime conformance and lifecycle regression suite | P1 |

## 10. Risks and decisions requiring confirmation

| Risk / question | Recommendation |
|---|---|
| V2 contribution is lost during `into_legacy()` | Fix normalization first; one authoritative validated representation |
| Existing model-provider semantics break | Keep legacy model-provider behavior unchanged |
| Duplicate provider/capability identity | Stable CapabilityId plus provider binding; generation remains private owner metadata |
| Long jobs outlive Agent turns | Separate invocation/job lifecycle from conversation lifecycle |
| Cancellation cannot stop vendor compute | Report cancellation acceptance honestly; enforce local deadlines and quotas |
| Event stream overwhelms host | Bounded queues, coalesced progress, reliable terminal events |
| Binary output inflates memory | Host-managed artifact streams and opaque references |
| Generation replacement removes active provider | Depend on atomic contribution publication and generation draining |
| WIT/process protocol compatibility | Versioned protocol negotiation and old-runtime conformance tests |
| Remote descriptor is mistaken for permission | Discovery is advertisement only; enforce grant and policy on every invocation |
| Remote artifact URI leaks host paths | Opaque custody references and authenticated artifact transfer |

## 11. Decision summary

1. **Extend Ferris, do not create a parallel plugin framework.**
2. **Reuse `capability::CapabilityProvider` and the existing Capability catalogue/workspace.**
3. **Add a BSH-side Ferris Capability Adapter with generation-owned registration leases.**
4. **Add `capability-provider` as a new contribution kind; preserve `model-provider` as the legacy model-settings contribution.**
5. **Complete the Capability System's declared streaming/progress/cancellation semantics.**
6. **Use host-managed ArtifactRefs for large binary outputs.**
7. **Use existing Process/Cordis/WASM runtime families for Python, JavaScript and WASM providers.**
8. **Reuse Federation signed discovery, assembly and remote provider dispatch; extend it for events, cancellation and artifact transfer.**
9. **Do not add one Ferris RuntimeKind or one core crate per model modality.**

The intended result is that a third-party developer can ship a Ferris extension that provides image generation, video understanding, 3D reconstruction or any other typed capability, while BSH Core remains independent of the vendor, model architecture and inference framework.


## 12. Normative integration constraints (architecture alignment)

This section makes the integration with the Contribution Catalog and Generation Lifecycle Contract explicit. If an illustrative API elsewhere in this RFC appears to conflict with these constraints, this section and the two related contracts take precedence.

### 12.1 One publication authority

A Ferris capability provider is a generation-owned executable contribution, not an independently published service registration.

- The candidate provider descriptor, adapter/dispatch handle and ownership metadata are prepared inside the same `PreparedBshContributions` candidate as the generation's other contributions.
- The BSH `PublishedContributionRoot` (the implementation of the Contribution Catalog publication boundary) is the single publication authority. Its immutable snapshot must contain the capability-provider projection alongside Agent, command, panel and other projections.
- A successful commit makes all of those projections visible at one publication revision and one linearization point.
- The Capability Catalogue, Assembly and Workspace remain the public capability semantics and execution APIs. Their BSH-facing catalogue/provider view must be derived from the committed publication snapshot; they must not maintain a separately mutable Ferris registration authority.
- Candidate validation, duplicate detection and policy checks happen before publication. No extension code, provider activation callback, process I/O or GUI work runs inside the publication critical section.
- Abort and retirement use the exact ContributionOwner. An old generation must never remove a replacement provider sharing the same public ProviderId or CapabilityId.

This is an integration requirement, not a mandate to place all Capability System internals in ferris-core. The adapter and projection remain in the BSH integration layer.

### 12.2 Identity and scope

The RFC adopts the identity model in the Ferris Generation Lifecycle Contract and Contribution Catalog:

| Identity | Meaning in capability integration |
|---|---|
| ExtensionId | Package identity |
| ExtensionInstanceId | One host/workspace/session activation scope |
| GenerationId | Exact immutable activation attempt |
| ContributionOwner | Exact ExtensionInstanceId + GenerationId owner token |
| ProviderId | Stable provider identity within an ExtensionInstanceId namespace |
| CapabilityId | Public capability/operation identity |
| InvocationId | One execution attempt, unique within the host/federation correlation domain |
| RuntimeHandle | Generation-scoped execution endpoint |
| RuntimeProcessId | Optional shared process identity; not a generation identity |

ProviderId stability must not cause generation ownership to be lost. A new generation may publish a replacement with the same ProviderId, but the dispatch entry and request pin always resolve to the exact GenerationId in the pinned publication snapshot.

### 12.3 Workspace lifecycle is not Ferris generation lifecycle

`WorkspaceLifecycle` and Ferris `Generation` have different owners and different purposes.

- Ferris Generation owns extension activation, RuntimeHandle, contributed provider registrations and generation-scoped resources.
- WorkspaceLifecycle owns workspace admission, workspace concurrency budgets, dependency activation order and workspace-scoped resources.
- A Workspace may use a provider without owning the provider's Ferris RuntimeHandle.
- `WorkspaceLifecycle::shutdown()` MUST NOT shut down a Ferris Generation merely because one Workspace stopped using it.
- `CapabilityProvider::activate()/deactivate()` MUST NOT be interpreted as Ferris Generation start/stop. For a shared Ferris adapter, these hooks may manage only provider-local resources with explicit ownership/ref-count semantics, or be no-ops where activation is already governed by Ferris.
- If provider-specific resources are allocated per Workspace, represent them with a workspace-scoped lease/reference. Release that lease when the Workspace stops; retire the provider/runtime only when the owning Ferris Generation is retired and its admitted calls have drained.
- If a provider is shared by multiple Workspaces, stopping or suspending one Workspace must not disrupt calls admitted by another Workspace.

The implementation must add conformance tests for two Workspaces using one Ferris provider, shutting down either Workspace independently, and replacing the owning Generation while both have in-flight calls.

### 12.4 Invocation pinning and cancellation

Capability selection, publication revision acquisition and GenerationRequestLease acquisition form one admission operation. The invocation retains the exact generation pin until its terminal outcome and provider cleanup policy are complete.

Cancellation and deadline expiry must be observed during execution, forwarded to the exact provider InvocationId, and treated as a request to stop underlying work—not merely as dropping the caller's Future. Provider cancellation is idempotent. The host emits exactly one terminal outcome and records whether underlying work actually stopped, remains uncertain, or exceeded the cleanup deadline. A provider that cannot stop underlying vendor/GPU work must declare that limitation and remain subject to host quotas and admission policy.

### 12.5 Artifact custody and lifecycle independence

The shared Artifact contract is the single semantic contract for local Capability outputs, Ferris provider inputs/outputs and Federation transfers. Existing Federation artifact storage/cleanup may remain a backend or custody implementation, but it must not create a second incompatible ArtifactRef identity or authorization model.

Artifact lifetime is independent from ExtensionInstanceId and GenerationId lifetime. Retiring an extension generation must not automatically invalidate an artifact already committed to user/workspace custody. Artifact retention, deletion and access are governed by explicit artifact owner, principal/workspace grants, retention policy and provenance. Remote references identify custody node plus opaque ArtifactId; discovery visibility does not grant artifact read permission.

### 12.6 Required implementation gates

Before implementing FCP-04/FCP-05 provider registration, the implementation plan must include:

1. Extend `PreparedBshContributions` and `PublishedContributionSnapshot` with the capability-provider projection.
2. Make provider discovery/dispatch resolve from the pinned publication revision.
3. Add ExtensionInstanceId and exact ContributionOwner to provider registration and invocation metadata.
4. Define workspace-scoped provider use/activation leases without transferring Ferris RuntimeHandle ownership.
5. Add failure-injection tests for prepare/commit/abort, stale-generation retirement, and multi-Workspace use.

FCP-01 through FCP-03 may proceed independently where they do not assume a conflicting publication API. FCP-04 and FCP-05 are blocked on these integration gates.


### 12.7 Capability Catalogue projection and Workspace admission

This section defines the concrete BSH integration boundary. It intentionally preserves the existing Capability System and its non-Ferris providers.

#### Catalogue is metadata, not a second Ferris publication authority

The current Capability System separates descriptor metadata from executable provider instances:

- `Catalogue` stores capability descriptors and performs descriptor/surface conflict checks.
- `AssemblyEngine` consumes a Catalogue view to resolve capability bindings.
- `AssemblyPlan::activate()` receives the executable `CapabilityProvider` instances separately.
- `WorkspaceRuntime` builds its dispatch table from the resolved composition and provider instances; it does not own or publish the Catalogue.

The BSH integration MUST preserve this separation. It MUST NOT move the entire Capability Catalogue into `PublishedContributionRoot`, replace the existing Native/Builtin registration path, or introduce a second mutable Ferris provider registry.

#### Build a revision-consistent BSH capability view

The BSH integration SHOULD construct a short-lived assembly view from two inputs:

1. The existing Native/Builtin Catalogue and provider instances, using their current registration path.
2. The Ferris capability-provider projection from exactly one committed `PublishedContributionSnapshot`.

Conceptually:

```rust
struct BshCapabilityView {
    publication_revision: u64,
    catalogue: Catalogue,
    providers: Vec<Arc<dyn CapabilityProvider>>,
}
```

This is illustrative, not an existing API requirement. The implementation may use a different private type if it preserves the invariants below.

Construction rules:

- Clone or otherwise derive a temporary Catalogue view from the existing Native/Builtin Catalogue; do not mutate the shared native Catalogue to publish Ferris entries.
- Add the validated Ferris descriptors from one `PublishedContributionSnapshot` using the existing Catalogue conflict validation.
- Combine the unchanged native provider instances with Ferris adapters from that same snapshot.
- Record the publication revision on the view for diagnostics and consistency assertions.
- If descriptor insertion, provider identity validation or composition fails, reject the view; do not partially publish it.
- Do not call extension code, perform process I/O or run asynchronous provider discovery while holding the publication lock. Descriptors and adapters must already be prepared and validated in the candidate.
- Never resolve a descriptor from revision N and its executable provider from revision N+1.

The temporary view is an assembly input, not a new global registry. Native providers continue to be registered and managed through their existing APIs. Only Ferris-owned entries are sourced from the BSH publication snapshot.

#### Preserve existing non-Ferris providers

The integration MUST be additive:

- Existing Builtin, Resource, Remote and other non-Ferris providers retain their current registration and lifecycle semantics.
- Existing Catalogue construction and direct Capability System users remain source-compatible unless a separately reviewed API change is required.
- A duplicate capability ID or surface conflict between native and Ferris descriptors MUST fail candidate preparation or view construction according to the existing Catalogue rules. Ferris publication MUST NOT silently overwrite native entries.
- Removing or replacing a Ferris contribution MUST remove only entries owned by its exact `ContributionOwner`; it MUST NOT unregister a native provider or a newer Ferris generation that reuses the same public ProviderId.
- Regression tests MUST prove that native-only workspaces behave identically before and after Ferris capability support is enabled.

#### Pin publication revision and exact generation at invocation admission

A Workspace may outlive the publication revision from which it was assembled. Therefore holding an `Arc<dyn CapabilityProvider>` in its dispatch table is not sufficient permission to start new work on an old generation.

Each Ferris adapter invocation MUST perform an admission operation against the publication authority:

1. Identify the adapter's exact `ExtensionInstanceId`, `GenerationId` and `ContributionOwner`.
2. Acquire the current publication read-side synchronization.
3. Confirm that the exact owner/generation is still admitted by the committed publication state.
4. Acquire a `GenerationRequestLease` for that exact generation before releasing the publication synchronization.
5. Retain the lease until the invocation reaches its terminal outcome and provider cleanup policy has completed.

The existing aggregate request-acquisition path, which pins every generation in a publication snapshot, MUST NOT be reused for ordinary capability invocations. Capability calls pin only the generation that owns the selected Ferris provider. This prevents an unrelated extension's in-flight call from delaying retirement of every other generation.

The implementation SHOULD add a narrowly scoped exact-generation admission API to the BSH publication/generation integration. It MUST preserve the existing aggregate admission semantics for callers that intentionally require a whole-host request snapshot.

The publication synchronization must linearize generation admission against commit/retirement. A stale Workspace may retain an old adapter object, but after its generation stops admitting requests, a new invocation through that adapter MUST fail with a typed unavailable/retired error. An invocation that acquired its lease before retirement may drain according to the generation lifecycle contract.

#### Workspace activation and shutdown do not own Ferris runtime lifecycle

The existing `CapabilityProvider::activate()/deactivate()` hooks are Workspace lifecycle hooks. For a Ferris adapter they MUST NOT start, stop or dispose the shared Ferris Generation or RuntimeHandle.

If a provider requires per-Workspace resources, the adapter may maintain an explicit Workspace-scoped lease/reference and release only that lease on deactivation. Ferris Generation retirement remains owned by the Ferris Extension Manager and BSH publication lifecycle. A Workspace shutdown MUST NOT interrupt another Workspace using the same Ferris provider.

#### Required conformance tests

At minimum, add tests for:

1. Native-only provider registration and invocation are unchanged.
2. Native and Ferris descriptors are merged into one temporary view without mutating the native Catalogue.
3. Duplicate IDs and surface names fail without partial publication.
4. Descriptor, adapter, owner and publication revision all originate from the same committed snapshot.
5. A Workspace assembled at revision N cannot start a new invocation on a Ferris generation retired by revision N+1.
6. An invocation admitted before replacement retains the exact old-generation lease until terminal cleanup.
7. A capability invocation pins only its owning generation; unrelated generation retirement is not blocked.
8. Two Workspaces sharing one Ferris provider can independently activate and shut down without stopping the shared generation or disrupting the other Workspace.
9. Native, Resource and Remote provider regression suites continue to pass.


### 12.8 Ferris invocation admission boundary

The first implementation MUST enforce Ferris generation admission inside the BSH Ferris Capability Adapter. It MUST NOT add a generic admission hook to `CapabilityProvider` or `WorkspaceRuntime` in the first implementation.

This decision follows the existing separation of concerns:

- `WorkspaceRuntime` selects a provider from its already-resolved dispatch table and enforces workspace-level budgets.
- `CapabilityProvider::invoke()` is the existing provider execution boundary.
- Only the Ferris adapter owns a Ferris `GenerationId` / `ContributionOwner` and therefore only that adapter needs Ferris generation admission.
- Native, Builtin, Resource and Remote providers do not have Ferris generation ownership and must not acquire a new lifecycle obligation merely to support Ferris.

#### Required admission sequence

A Ferris adapter MUST hold an `Arc<PublishedContributionRoot>` (or an equivalent host-owned admission handle), its exact `ExtensionInstanceId`, `GenerationId` and `ContributionOwner`.

At the beginning of `CapabilityProvider::invoke()`, before dispatching work to the Ferris runtime, it MUST:

1. Read the current `PublishedContributionSnapshot` under the publication root's read lock.
2. Find the exact generation and verify that its contribution owner matches the adapter's immutable owner identity.
3. Call `Generation::try_acquire_request()` while still holding the publication read lock.
4. Release the publication lock and retain the resulting lease for the complete provider invocation and its required cleanup.
5. Reject the invocation with a typed unavailable/retired error if the generation is absent, the owner does not match, or admission is closed.

The publication writer already takes the corresponding write lock, closes admission on replaced/retired generations and swaps the immutable snapshot while holding that lock. Therefore the read-side lookup plus `try_acquire_request()` is the linearization point:

- If admission wins first, the old generation has a request pin and may drain after publication replaces it.
- If publication wins first, the old generation is no longer in the current snapshot and/or its admission is closed; the stale adapter cannot start new work.
- An unrelated publication revision change does not invalidate an adapter whose exact generation and owner remain present. Do not require equality with the Workspace's original revision; require exact current generation ownership.

The API should be narrowly scoped, for example:

```rust
fn acquire_generation_request(
    &self,
    generation: GenerationId,
    owner: &ContributionOwner,
) -> Result<GenerationRequestLease, PublicationError>;
```

The signature is illustrative. The implementation may return a host-owned lease wrapper rather than exposing `GenerationRequestLease` directly. The check and lease acquisition MUST remain inside one publication read-side critical section.

Do not reuse the existing aggregate `acquire_request()` for capability dispatch: it pins every generation in the root. Do not perform a separate unlocked lookup followed by `try_acquire_request()`; that creates a check/use race with publication.

#### Lease release and retirement reaping

The adapter's request lease MUST remain alive until the provider operation has reached a terminal state and the adapter's cleanup contract has completed. Releasing the caller's future is not proof that external process, GPU or remote work has stopped.

The host-owned lease wrapper SHOULD release the generation pin and then trigger the existing retired-generation reaper. This is important because `PublishedContributionRoot::reap_retired()` currently retries the retired queue when called; a generation lease dropping to zero must not leave retirement finalization dependent indefinitely on an unrelated later publication or request.

The wrapper must not run extension code or blocking cleanup from its destructor. It may only release the RAII pin and schedule/trigger the host's bounded reaping mechanism. Any asynchronous shutdown remains outside the publication lock and outside `Drop`.

#### Keep Workspace cancellation as a separate, explicit work item

This admission design does not claim that current Workspace cancellation is complete. The current `WorkspaceRuntime::invoke_operation()` checks cancellation before dispatch and applies a deadline with `tokio::time::timeout`; it does not currently race an active provider invocation against mid-flight cancellation or call `CapabilityProvider::cancel()` when the deadline expires.

Therefore:

- FCP-04/FCP-05 may implement exact generation admission and pin ownership without changing the public provider trait.
- FCP-08 MUST close the cancellation gap before production use of long-running Ferris providers: it must correlate cancellation to the exact `InvocationId`, invoke provider cancellation, apply a bounded cleanup deadline, and preserve the generation pin until the provider cleanup policy completes.
- A timeout that merely drops the caller future MUST NOT be treated as proof that the underlying operation stopped.
- Until FCP-08 is complete, long-running Ferris providers MUST NOT claim reliable cancellation or release generation-owned runtime resources while their underlying work may still be active.

#### Why no generic admission hook yet

A generic `CapabilityProvider::admit()` hook would require a new cross-provider lease abstraction, default behavior, ownership semantics and error mapping for providers that have no Ferris generation. A `WorkspaceRuntime` hook would also couple the generic Capability crate to a BSH/Ferris-specific publication concern or require a broader host extension point.

Neither is justified by the current source architecture. Revisit a generic hook only if a second, independent provider family demonstrates the same admission/lease requirement. Until then, the Ferris adapter is the narrowest correct boundary.

#### Required race and lifecycle tests

1. Pause adapter admission after acquiring the publication read lock; concurrently attempt generation replacement. Verify replacement waits, then old invocation owns a valid pin.
2. Commit replacement before adapter admission; verify the stale adapter is rejected and the replacement remains published.
3. Publish an unrelated extension while an adapter is active; verify the still-current generation remains admissible.
4. Reuse the same public ProviderId in a replacement generation; verify the old adapter cannot acquire the replacement generation's lease.
5. Verify an invocation lease is held through provider completion and cleanup, then released exactly once.
6. Verify lease release schedules retired-generation reaping without requiring an unrelated subsequent user request.
7. Verify a caller timeout does not falsely mark an underlying process/GPU/remote operation as stopped; cover the FCP-08 cancellation path separately.
8. Verify Native/Builtin/Resource/Remote providers require no new admission implementation and retain their existing invocation behavior.



### 12.9 Exact-generation admission API and implementation contract

The first implementation should expose one narrow BSH-internal operation:

```rust
pub(crate) fn acquire_generation_request(
    &self,
    generation_id: ferris_sdk::GenerationId,
) -> Result<GenerationRequestPin, PublicationError>;
```

The exact return type is host-owned and MUST NOT leak into `capability` or `ferris-sdk`. It may wrap `GenerationRequestLease` and the publication root's retired-queue handle.

#### Lookup and admission

The implementation MUST perform the following sequence:

```rust
let current = read(&self.current);
let candidate = current
    .generations
    .get(&generation_id)
    .ok_or(PublicationError::GenerationNotFound(generation_id))?;

let lease = candidate
    .generation
    .try_acquire_request()
    .map_err(PublicationError::GenerationAdmission)?;

Ok(GenerationRequestPin::new(lease, Arc::clone(&self.retired)))
```

This is a contract sketch, not a requirement to expose the candidate reference. The read guard MUST remain alive through `try_acquire_request()`. Do not call `snapshot()` first and acquire the lease later: that would split lookup from admission and reintroduce the publication race.

The generation map key is the exact activation identity. The current `GenerationId` is a UUID allocated for each activation, while `PreparedBshContributions` currently stores that `Generation` directly. The first implementation MUST verify that the map key equals `candidate.generation.id()` (an invariant check) and MUST NOT resolve an old adapter by `ExtensionId` alone. A future explicit `ExtensionInstanceId` / `ContributionOwner` can strengthen ownership modeling, but is not a prerequisite for this exact-generation gate and must not be invented as an already-existing API.

The writer-side ordering already present in `publish_batch`, `replace_all_batch` and `retire` is the other half of the proof: those operations take the write lock, close admission on removed generations and replace the snapshot before releasing the lock. Thus the reader-side lookup and lease acquisition are atomic relative to retirement.

#### Pin wrapper and retired reaping

A host-owned `GenerationRequestPin` SHOULD be non-Clone and own exactly one `GenerationRequestLease`. If cloneable sharing is later needed, expose explicit shared semantics rather than silently creating multiple logical request pins.

The wrapper should retain a clone of the root's retired-queue handle. Its `Drop` implementation must release the generation lease before retrying the retired queue. Since Rust drops struct fields after the `Drop::drop` body, the implementation cannot simply call the reaper from `Drop` and expect the lease field to have been released. One safe synchronous shape is an `Option<GenerationRequestLease>`: take and drop the lease explicitly, then call the queue-only reaper. The queue reaper must remain bounded, must not invoke extension code, and must not perform asynchronous runtime shutdown while holding the queue mutex.

If implementation review shows that final candidate destruction can run expensive or extension-controlled destructors, replace synchronous reaping with a host-owned bounded scheduling signal. Do not move arbitrary cleanup into `Drop`.

#### Error mapping

The publication layer should preserve typed errors:

- Missing exact generation: `PublicationError::GenerationNotFound`.
- Present generation but admission closed/revoked: `PublicationError::GenerationAdmission`.
- Internal key/candidate identity mismatch: invariant violation, surfaced as an internal publication error and logged with both identities; never fall back to ExtensionId lookup.

The Ferris Capability Adapter should map missing/closed admission to a stable Capability-level unavailable/retired error. It should not expose Ferris internals to callers or silently retry against a replacement generation.

#### Cancellation and pin lifetime

The pin is held across the complete adapter operation, not merely until dispatch is accepted. It may be released only after the provider operation is terminal and all cleanup required by its execution contract is complete.

The current Workspace deadline wrapper drops the provider future on timeout. Consequently, the adapter MUST NOT claim that an arbitrary external process, GPU job or remote request has stopped merely because its Rust future was dropped. FCP-08 must provide invocation-correlated cancellation and a cleanup/drain contract. Until that work lands, production use of long-running Ferris providers is blocked; short operations must still document whether dropping their future guarantees underlying work termination.

#### FCP-04.1 acceptance criteria

1. Exact-generation acquisition succeeds for a currently published, open generation.
2. Acquisition fails after exact-generation retirement, even if a replacement has the same ExtensionId.
3. Acquisition of one generation does not increment request counts for unrelated generations.
4. A concurrent retire/replace is linearized against acquisition by the publication RwLock: the result is either a valid pre-retirement pin or a typed rejection, never an unpinned accepted request.
5. An unrelated publication revision change leaves a still-published generation admissible.
6. A pin is released exactly once; the retired queue is retried after that release.
7. No extension callback, async shutdown or unbounded work runs under the publication lock or retired-queue mutex.
8. No public `CapabilityProvider`, `WorkspaceRuntime` or `ferris-sdk` API changes are required for this step.
9. Tests cover lock ordering with barriers/channels rather than relying on sleeps or probabilistic stress alone.
