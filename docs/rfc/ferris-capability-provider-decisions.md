# Ferris Capability Provider: Implementation Decisions

- **Status:** Accepted for implementation
- **Date:** 2026-12-30
- **Tracking:** #537
- **Related:** [Implementation Design](ferris-capability-provider-implementation-design.md)

This document resolves the open design decisions in section 17 of the
implementation design.

## D1 — Canonical manifest representation

Manifest 2.0 remains the single wire format. `ferris-core` validates
`capability-provider` payloads (`descriptor`, `handler`, `protocol`) and
normalizes them into `ContributesSpec::capability_providers:
Vec<CapabilityProviderContribution>`. Only `ManifestV2::into_legacy` produces
that field; no subsystem re-parses raw Manifest 2.0 payloads. Unknown
contribution kinds and invalid payloads fail validation before activation.
Existing legacy and `model-provider` manifests are unchanged.

## D2 — SDK handler registration and handshake

The manifest declares provider contributions and handler ids. An
`Extension` registers `NamedCapabilityHandler` values through
`Extension::capability_handlers()`, which becomes the activation-owned handler
set. `validate_handler_binding` requires an exact match: every declared handler
must be registered and no undeclared handler may be exposed. Before
publication, the host calls `Runtime::describe_capability_handler(handler)` and
compares the runtime descriptors with the shipped descriptor document; any
identity, schema, permission, limit or feature difference fails staging.

## D3 — Event API

The shared `capability::EventSink` is a bounded, ordered, non-blocking log per
invocation with host-assigned monotonic sequence numbers, progress coalescing,
bounded bytes/events, and exactly one terminal outcome. Existing
`CapabilityProvider` implementations keep working through the default
`invoke_with_events`, which calls `invoke()` and emits only its terminal result.
Providers that override it can stream bounded events. Workspace dispatch
selects on caller cancellation and the effective deadline, calls
`CapabilityProvider::cancel` with a bounded grace period, and emits the
terminal outcome when the provider did not. The SDK wraps the sink with
ergonomic helpers.

## D4 — Job identity and durability

`JobId` is the invocation identity in the in-memory `JobManager`. The manager
retains bounded job state and events until an explicit retention expiry; it
does not persist jobs across host restart and does not advertise durability.
Cancellation is idempotent and marked as requested until the invocation reaches
a terminal state; the manager never claims provider compute has stopped.

## D5 — Shared artifact contract

`capability::ArtifactRef` is the one artifact descriptor for local providers,
extension providers and Federation. Identity is an opaque `ArtifactId`; custody
is opaque and never carries a storage path. `ArtifactService` owns streaming
uploads/downloads, resumable uploads, SHA-256 integrity, MIME sniffing, quotas,
authorization on every read, revocation, expiry and garbage collection. Large
binary outputs use `CapabilityContent::Artifact`; inline content is bounded by
`ArtifactQuotas::max_inline_bytes`. Federation reuses the descriptor and
transfers bounded chunks only after the peer is trusted and the owner granted
that node per-artifact access.

## D6 — Permission names

Descriptor `Permission` values are reconciled with the existing Ferris
capability catalogue: the base before an optional `:` scope must parse as
`ferris_core::capability::Capability` and must already be declared in the
package's manifest `capabilities.required` or `capabilities.optional`.
Anything else fails loading before publication, so a descriptor cannot broaden
manifest authority. Runtime invocations remain governed by the existing
policy engine, publication snapshot and peer grant store.

## D7 — Process and WASM versioning

Process keeps protocol major `1.0` and adds capability methods
(`capability/describe`, `capability/invoke`, `$/capability.event`,
`$/capability.cancel`, and guest-initiated `host/artifact_upload` /
`host/artifact_read`). Capability support is negotiated by the initialize
handshake and the describe handshake. WASM adds a new exported
`capability-provider` interface, a `capability-host` import interface and a new
`bsh-extension-capability` world; the existing `bsh-extension` world is
unchanged so older components keep loading. The host selects the capability
world when the component exports the capability interface.

## D8 — Publication-root integration

`PublishedContributionSnapshot` carries the immutable
`capability_providers` projection built from the same generation set and
revision as tools, commands and panels. Provider entries are hidden while a
generation is suspended and reserved names participate in duplicate-name
validation. `PublishedContributionRoot::acquire_request()` pins every visible
generation and `ContributionRequestView::pinned_capability_provider` binds a
provider handle to that exact generation lease. Direct admissions acquire a
generation lease in the adapter; replacement closes N to new admissions while
pinned N requests finish, and retirement removes only the exact generation id.
Adapter deactivation and drop never stop a shared runtime process.

## Implementation notes and explicit limits

- Existing capability identity is provider-qualified (`<provider>/<name>`), so
  two providers exposing the same local capability name produce two distinct
  provider-qualified ids that participate in normal catalogue/composition
  selection. Changing the identity shape was out of scope.
- Federation remote invocation carries cancellation and verified artifact
  chunk transfer. Remote capability event streaming (progress/chunk forwarding
  over Federation) and durable job recovery are not implemented and are not
  advertised.
- The TypeScript SDK covers Process extensions; the Cordis runtime does not yet
  expose the capability-provider host API.
- WASM capability support is host-side and WIT-versioned; an independently
  built capability component fixture is not checked in.
