# RFC: VS Code Extension Host Runtime and Session Management

- **Status:** Draft
- **Parent:** [Extension Platform Integration](extension-platform-integration.md)
- **Decision class:** Runtime / Process / Lifecycle / Reliability

## 1. Purpose

Define how BSH runs unmodified VS Code extensions using an upstream-compatible Extension Host while preserving Ferris package lifecycle and BSH Runtime Host ownership.

The structural mismatch is:
- Ferris `Runtime` is instantiated for a package and exposes `start`, `invoke` and `shutdown`.
- A VS Code Extension Host is a process/session that can load multiple extensions and multiplex extension-host RPC.
- Package lifecycle and process lifecycle are therefore not interchangeable.

## 2. Responsibilities

### 2.1 Runtime Host supervisor

The Runtime Host owns Host Pool and Session records, process creation/termination, environment construction, protocol connection, health, host profiles, restart policy and the correlation between Ferris package instances and host sessions.

### 2.2 Ferris package runtime adapter

One adapter instance is created for each installed VSIX package. It resolves the original extension identity and entry metadata, acquires membership in a compatible Host Session, requests activation/deactivation, publishes supported contribution descriptors, routes contribution invocations and releases its membership lease.

It MUST NOT own or unconditionally terminate a process shared by other packages.

### 2.3 Upstream Extension Host

The upstream-compatible host executes extension JavaScript, implements VS Code activation semantics and owns extension-host-side API objects and protocol endpoints. It is not a BSH Agent Runtime and does not own BSH sessions, tasks, approvals or durable state.

### 2.4 Placement in the existing BSH process model

The repository audit changes the integration placement from an abstract Runtime Host assumption into a concrete migration requirement:

- The standalone `bsh host` already constructs `runtime::agent_exec::AgentExecutor`, which builds Agents through the shared `caps` assembly.
- That assembly calls `extension::install_with_fibers`; `extension/host.rs` currently stores the Ferris ExtensionHost in a process-global `OnceLock`.
- The TUI uses `RuntimeClient` to reach `bsh host`. The GUI's current `ui/shell.rs::spawn_turn` still builds an Agent and starts `Runner` in the GUI process.
- Therefore GUI and TUI share code and durable state but do not yet share one live Ferris manager or one Agent process.

**Target:** the Runtime Host process owns the Ferris ExtensionManager and VS Code Host Pool. The GUI and TUI are clients. The GUI remains the owner of GPUI and editor state; the Runtime Host must broker window-bound VS Code API calls to the owning GUI client through a typed, correlated reverse-request channel.

The current Runtime Host `ServerFrame` contract does not yet provide that general reverse Workbench request/response mechanism. Add it as an explicit Application Contract extension before implementing QuickPick, InputBox, Webview or editor APIs. TUI must return a typed unsupported-capability result for UI APIs it cannot provide.

Do not instantiate a second independent Ferris manager in the GUI and call that a shared Runtime Host. The first Headless PoC may run without GUI migration, but full GUI/TUI shared-session acceptance is blocked on moving GUI turn execution from its local `Runner` path to `RuntimeClient` (or proving an equivalent single execution authority).

## 3. Host profile and sharing key

RSCode's audited implementation uses one Extension Host process per workbench window, with multiple extensions in that process. For BSH, the host profile must therefore include the owning workbench/window identity whenever the VS Code API state is window-specific. The Runtime Host owns and supervises these sessions; the GPUI thread remains the owner of actual window state.

The enabled extension set is not a stable profile identity dimension. Store it as a monotonically increasing profile generation so enable/disable/update can reconcile the desired set without changing the workspace/window/trust identity.

A Host Session is shareable only when all security and compatibility dimensions match.

Illustrative key:

```rust
struct HostProfileKey {
    workspace_id: WorkspaceId,
    workspace_root_fingerprint: String,
    host_build: String,
    api_target: String,
    runtime_arch: String,
    trust_domain: TrustDomainId,
    workbench_instance_id: WorkbenchInstanceId, // window/editor/tab authority
}
```

Use existing BSH identity types where available. Do not persist raw secrets or untrusted display names in the key.

A profile includes canonical workspace authority, extension roots and enabled set, pinned host/Node build, API target, environment allowlist, trust/sandbox policy, resource limits and restart policy.

Two extensions MUST NOT share a host when they differ in workspace authority, trust domain, sandbox policy or incompatible host/API target. Cross-workspace sharing is out of scope for the first release.

## 4. Process and session model

```mermaid
flowchart TB
  SUP["Runtime Host: VscodeHostPool"]
  P1["Host Profile: workspace A / trusted"]
  P2["Host Profile: workspace B / restricted"]
  H1["Extension Host Session A"]
  H2["Extension Host Session B"]
  R1["Ferris runtime handle: extension A"]
  R2["Ferris runtime handle: extension B"]
  R3["Ferris runtime handle: extension C"]
  R4["Ferris runtime handle: extension D"]
  SUP --> P1 --> H1
  SUP --> P2 --> H2
  R1 --> H1
  R2 --> H1
  R3 --> H2
  R4 --> H2
```

One Host Session may serve multiple Ferris package runtime handles. One runtime handle belongs to exactly one Host Session at a time.

Illustrative domain records:

```rust
struct VscodeHostSession {
    id: HostSessionId,
    profile: HostProfileKey,
    process: ProcessIdentity,
    protocol: ProtocolConnection,
    state: HostSessionState,
    members: Set<ExtensionInstanceId>,
}

struct VscodeExtensionMembership {
    extension: ExtensionId,
    host_session: HostSessionId,
    activation_state: ExtensionActivationState,
    lease: HostMembershipLease,
}
```

These are conceptual records, not proposed public SDK types.

## 5. Lifecycle

### 5.1 Host Session states

`Created`, `Starting`, `Handshaking`, `Ready`, `Degraded`, `Restarting`, `Draining`, `Stopped`, `Failed`.

### 5.2 Extension membership states

`Registered`, `Activating`, `Active`, `Deactivating`, `Inactive`, `Failed`, `Quarantined`.

Host and extension state MUST be tracked independently. A host can be Ready while one extension is Failed. A host crash transitions all active memberships to a recoverable failure state, not to successful deactivation.

### 5.3 Start and activation sequence

The RSCode source audit pins a concrete launch sequence for VS Code 1.150.0: local Unix socket or Windows named pipe; child runtime launch with `VSCODE_EXTHOST_IPC_HOOK`; host `Ready`; parent sends `IExtensionHostInitData`; host `Initialized`. The transport uses upstream PersistentProtocol framing (13-byte header) and rpcProtocol messages. BSH must reproduce the upstream contract from its own pinned source revision, not copy these bytes as an unversioned protocol.

1. Ferris plans the package and resolves its runtime adapter.
2. Runtime Host selects a Host Profile based on workspace, host build and trust policy.
3. Host Pool reuses a Ready compatible session or creates one.
4. Process supervisor starts the pinned host with a sanitized environment and explicit IPC endpoints.
5. Protocol handshake validates protocol/build compatibility.
6. Package runtime requests extension registration/activation using the upstream-supported mechanism.
7. Adapter waits for activation result with a bounded timeout.
8. On success, it returns supported contribution descriptors to Ferris.
9. Ferris commits activation and contribution leases.
10. On failure, package activation rolls back and releases membership; the shared process remains alive if other members use it.

Exact startup flags, handshake and activation calls MUST be taken from the pinned upstream/RSCode source revision and verified by integration tests. Do not invent a parallel startup protocol.

### 5.4 Disable, uninstall and upgrade

**Verified lifecycle limitation:** in RSCode revision `741b11c6f10106bfdd17699fcea16f883bec80c7`, `Session::applicable_delta` filters out removal of extensions whose activation has started. The live `$deltaExtensions` path therefore cannot be treated as a reliable per-extension unload operation for active packages. Host termination is the path that lets the Extension Host deactivate all loaded extensions.

Consequently, Ferris `Runtime::shutdown` for an activated VSIX must trigger a profile-generation reconciliation. The supervisor must send upstream `Terminate`, wait for a clean process exit up to a configured deadline, force-kill only after timeout, then start the desired extension set, complete the handshake, and restore remaining active members before reporting the profile transition complete. Do not copy RSCode's immediate kill in `Drop` as the BSH shutdown policy. If restoration fails, report the profile as degraded/failed and do not claim that the removed extension was safely unloaded.

- Disable changes the desired extension set and removes the package's BSH contribution leases; the supervisor restarts the profile when the extension has already activated.
- Uninstall waits for the old process to stop before removing package files.
- Upgrade installs a new immutable version, updates the desired profile generation and activates the new version after the restart boundary.
- A restart must not affect other profiles.
- The manager distinguishes desired package state from observed host state.

## 6. Host sharing and process isolation

Sharing is an optimization, not a security boundary. The process can access anything its OS identity and sandbox allow.

Default policy:
- Share only within the same workspace and trust domain.
- Separate restricted/untrusted extensions from trusted first-party extensions.
- Separate extensions requiring incompatible Node versions or host builds.
- Do not share across local and remote trust boundaries.
- Do not pass the full user environment by default.
- Do not inject BSH provider credentials or unrelated secrets.

The first release SHOULD prefer conservative isolation over maximum process reuse.

## 7. RPC transport requirements

RSCode's audited wire contract has two layers: a 13-byte PersistentProtocol frame header (type, sequence id, acknowledgement id, payload length; big-endian integers) and rpcProtocol messages (message type, request id, proxy id, method and JSON or mixed/binary arguments). Proxy identifiers are generated from upstream `extHost.protocol.ts`; they are not stable across upstream revisions.

The protocol transport must provide upstream-compatible framing, request/response correlation, notifications and bidirectional calls, ordered delivery, bounded frame size, backpressure, cancellation/timeouts where supported, EOF/process-exit detection, handshake/version negotiation and structured diagnostics.

Do not reuse BSH Runtime Contract framing unless an explicit adapter is defined. Do not expose internal VS Code RPC message names as BSH application commands.

## 8. Recovery and reliability

- Process exit closes the protocol connection and marks the session Failed.
- All member extensions transition to recoverable failure with the host reason.
- Restart uses bounded exponential backoff and a restart budget.
- Repeated crashes quarantine the implicated extension/profile based on evidence; do not automatically quarantine every member because one extension crashed.
- Recovery replays desired membership and activation policy, not stale in-memory RPC state.
- In-flight invocations fail with a typed host-unavailable error; they are not silently replayed unless explicitly idempotent.
- Shutdown is graceful first, bounded second, forceful last.
- A package release is lease-based. One member cannot terminate a host while other live members remain.

## 9. Observability

Record stable host and membership IDs, host build/API target, workspace/trust profile, process start/exit and status, handshake/activation duration, health transitions, restart count, quarantine reason, activation errors and RPC correlation IDs.

Logs redact credentials, environment secrets and private document content by default.

## 10. Acceptance tests

1. Start two package runtimes in one profile; verify one process and two independent memberships.
2. Disable one already-activated extension; verify the host profile restarts, the disabled extension is absent, and remaining members are restored.
3. Fail one activation; verify no leaked contribution lease or host reference.
4. Crash the shared host; verify all members become degraded and recover consistently.
5. Start extensions in two workspaces/windows; verify separate profiles by default.
6. Attempt to join profiles with different trust domains; verify rejection.
7. Send oversized/malformed frames; verify bounded failure without host corruption.
8. Cancel an invocation; verify cancellation or typed unsupported-cancellation.
9. Uninstall while another extension is active; verify files are not removed while referenced.
10. Restart Runtime Host; verify desired state is reconstructed without duplicate activation.

## 11. Open questions

- Which exact VS Code/RSCode Extension Host implementation and commit will be pinned?
- Does it expose per-extension activation/deactivation without restarting a shared host?
- What process model is required for local versus remote extension kinds?
- Can Node and host artifacts be shipped/licensed in BSH distributions?
- Which enforceable OS sandbox profile exists on each supported platform?

These are implementation gates, not details to guess.
