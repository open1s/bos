# RFC: VS Code Extension Integration on the Ferris Platform

- **Status:** Draft
- **Decision class:** Architecture / Runtime / Compatibility / Security
- **Target:** `open1s/bos`
- **Baseline branch:** `main`
- **Baseline commit:** `eb900d1b6060937d2e94e4e5d0f96779e17e9fde` (2026-12-13)
- **Primary implementation areas:** `crates/ferris-*`, `crates/bsh/src/extension`, `crates/bsh/src/runtime`, GPUI UI adapters
- **Related:** [BSH Extension Platform](../bsh-extension.md), [Ferris Framework](../ferris-framework.md), [Ferris Dynamic UI](../ferris-dynamic-ui-rfc.md), [Shared Runtime RFC](multi-interface-runtime.md), [VS Code Host RFC](vscode-extension-host.md), [Workbench Bridge RFC](vscode-workbench-bridge.md), [VSIX and Security RFC](vscode-package-security.md), [RSCode Source Audit](rscode-source-validation.md)

Normative terms MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used in the RFC 2119 sense. Code snippets are illustrative, not committed public APIs. This RFC authorizes design review only; it does not authorize implementation.

## 1. Summary

This RFC proposes adding compatibility with the Visual Studio Code extension ecosystem to BSH without making VS Code the native extension model of BSH.

The architectural rule is:

> Ferris remains the extension platform. The upstream VS Code Extension Host is an isolated compatibility runtime. BSH Runtime Host remains the execution authority. GPUI remains the owner of native presentation.

The integration reuses the existing Ferris package store, manifest, dependency planner, lifecycle manager, runtime resolver, capability policy and contribution lease model. It adds a VSIX importer, a VS Code runtime adapter, a shared Extension Host process/session manager, a VS Code RPC bridge and Workbench adapters.

It MUST NOT introduce a second Extension Manager, Agent Runtime, Tool Registry, permission authority, durable journal or UI renderer.

## 2. Goals

1. Install and manage VSIX packages through the existing BSH/Ferris extension management experience.
2. Run compatible extensions in an upstream-compatible Extension Host rather than reimplementing the VS Code API.
3. Support multiple VS Code extensions in a shared Extension Host process where the upstream host model permits it.
4. Expose BSH services to extensions through explicit adapters and policy-checked bridge calls.
5. Present supported VS Code Workbench contributions in GPUI without exposing GPUI types to extensions.
6. Keep GUI and TUI connected to the same BSH Runtime Host and extension state.
7. Make unsupported or partial APIs explicit and testable.
8. Keep the design open to future remote execution without implementing remote hosts in the first release.

## 3. Non-goals

- Replacing Ferris or converting native Ferris packages into VS Code packages.
- Implementing the VS Code API from scratch.
- Replacing GPUI with the VS Code Workbench.
- Guaranteeing compatibility with every extension or every VS Code API.
- Treating arbitrary Node.js extensions as sandboxed merely because their API calls are bridged.
- Building a new marketplace or package registry.
- Implementing Web, mobile or remote extension execution in the initial delivery.
- Making VS Code RPC a public BSH application protocol.

## 4. Repository baseline and existing building blocks

The following observations are based on the baseline commit above. They are a source map, not a claim that every target integration already exists.

| Existing area | Source | Reuse |
|---|---|---|
| Ferris package and manifest model | `crates/ferris-core`, `docs/bsh-extension.md` | Package identity, manifest validation and store |
| Generic extension lifecycle | `crates/ferris-core/src/manager.rs` | Plan, apply, activation and contribution ownership |
| Runtime contract and resolver | `crates/ferris-core/src/lib.rs` | Runtime factory seam |
| Standard runtime implementations | `crates/ferris-runtime` | Existing process and protocol runtime patterns |
| BSH Ferris host adapter | `crates/bsh/src/extension/host.rs`, `framework.rs` | Policy, ports, host integration and UI contribution wiring |
| Runtime application contract | `crates/bsh/src/runtime/contract.rs` | Client/Host command, query, event and projection conventions |
| Standalone Runtime Host | `crates/bsh/src/runtime/host.rs` | Single execution authority and durable state |
| Declarative extension UI | `crates/ferris-core/src/ui.rs`, `crates/bsh/src/ui/extension_panel.rs` | Existing native declarative UI |
| Surface contract and host | `crates/ferris-core/src/surface/`, `crates/bsh/src/extension/surface.rs` | Native composable UI capability model |

Important baseline facts:

- Ferris already defines a host-neutral `Runtime` with `start`, `invoke` and `shutdown`, plus a `RuntimeResolver` that constructs a runtime for a package.
- The BSH extension host currently has an application-process singleton and installs contributions into an Agent build. This is not the same ownership model as the standalone Runtime Host.
- The Runtime Host already has a transport-neutral application contract and extension-related projections, but the exact command/control surface and lifecycle ownership must be verified before implementation.
- Ferris UI and Surface contracts are not implementations of VS Code Workbench APIs. They remain separate contracts with shared host-owned presentation infrastructure where appropriate.

Implementation MUST begin with a source-level call-graph and ownership audit. If the baseline has changed, update this section before treating the file paths or behavior as current.

## 5. Architecture

### 5.1 Three planes

1. **Management plane — Ferris.** Owns package identity, validation, installation, dependency planning, enable/disable policy, lifecycle state and contribution leases.
2. **Execution plane — Runtime Host and compatibility runtimes.** Owns process supervision, runtime sessions, extension activation, health, restart and shutdown.
3. **Workbench integration plane — BSH clients.** Routes UI requests and editor/workspace operations to the correct GUI/TUI adapter. GPUI owns windows, focus, rendering and user interaction.

These are responsibility boundaries, not three new standalone services. They may initially be modules inside existing crates.

### 5.2 Component view

```mermaid
flowchart TB
  GUI["GPUI GUI"] --> APP["BSH Application Contract"]
  TUI["TUI"] --> APP
  APP --> HOST["BSH Runtime Host"]
  HOST --> MGMT["Ferris management adapter"]
  HOST --> BRIDGE["Workbench / service bridge"]
  MGMT --> STORE["Ferris Store + Manifest + Resolver + Lifecycle"]
  MGMT --> VCR["VS Code package Runtime adapter"]
  VCR --> POOL["VS Code Host Pool"]
  POOL --> NODE["Upstream-compatible Extension Host"]
  NODE <-->|"VS Code RPC"| VCR
  BRIDGE <--> GUI
  BRIDGE <--> TUI
  VCR --> POLICY["Ferris / BSH policy and audit"]
  BRIDGE --> POLICY
```

The VS Code RPC connection is private to the compatibility subsystem. BSH application clients use the existing Application Contract and versioning conventions.

### 5.3 Ownership rules

| Concern | Authority |
|---|---|
| Package identity and installed versions | Ferris package store |
| Dependency plan and activation ordering | Ferris ExtensionManager |
| VSIX-specific metadata and compatibility mapping | VS Code importer/provider |
| Node process and host session | Runtime Host's VS Code host supervisor |
| Per-extension activation state | Ferris lifecycle adapter, coordinated with VS Code Host |
| BSH Agent execution and durable session state | BSH Runtime Host |
| Authorization and audit | BSH/Ferris policy boundary |
| GPUI view, focus, input and rendering | GUI |
| TUI presentation | TUI adapter |
| VS Code protocol framing and RPC semantics | VS Code compatibility subsystem only |

No provider may bypass the authority listed for a concern.

## 6. Integration with Ferris

### 6.1 Keep the existing package manager

The VS Code provider MUST reuse Ferris package installation, version selection, dependency planning, lifecycle and contribution leases. Do not add a parallel `VscodeExtensionManager`.

A VSIX importer is a format adapter, not a second package manager. It validates and extracts the package, preserves upstream metadata and creates a BSH-owned package descriptor that identifies the original VS Code package.

The wrapper MUST preserve at least:

- Original publisher and extension identifier.
- Original version and VS Code engine compatibility range.
- Original `package.json` and package payload hash.
- Extension entry points and declared extension kinds.
- Declared activation events and contribution metadata.
- Provenance, source URL or local-file origin, and signature/integrity verdict.

The wrapper MUST NOT rewrite or silently normalize the original extension manifest.

### 6.2 Runtime adapter and shared host

The Ferris Runtime interface is package-oriented. A VS Code Extension Host is process-oriented and can host multiple extensions. The adapter therefore needs two levels:

- A **shared Host Pool** that owns Node processes, protocol connections and host sessions.
- A **package runtime handle** for each VSIX package, which joins a compatible host session, requests activation/deactivation and exposes the package's contributions through Ferris.

A package runtime MUST NOT own or unconditionally terminate a process shared by other packages. Host membership and process lifetime are managed by the Host Pool.

The first implementation SHOULD use one host profile per workbench window, workspace and compatibility/runtime profile, with multiple extensions per process where supported. A profile boundary includes the owning window/workbench, host version, workspace, environment and security policy. The enabled extension set is tracked as a profile generation rather than as stable profile identity. Different trust domains MUST NOT be co-located merely to reduce process count.

#### 6.2.1 Source-verified RSCode constraints

The [RSCode source audit](rscode-source-validation.md) verifies a concrete implementation against VS Code 1.150.0: one Extension Host process per workbench window; upstream host code copied, patched and bundled; Bun by default with a Node control path; local socket/named-pipe IPC; upstream Ready/init/Initialized handshake; and the upstream PersistentProtocol plus rpcProtocol wire formats.

Two design refinements follow:

- Host profile identity must include the owning workbench/window context when the host carries editor, tab and window state. Workspace and trust identity alone are not sufficient.
- The enabled extension set is a mutable **profile generation**, not part of the stable profile identity. A set change is a lifecycle transition within that profile.

The audited RSCode session excludes an extension from live removal once its activation has started. Therefore a Ferris runtime adapter cannot implement `shutdown()` as a simple membership decrement while leaving that extension executing. For an activated extension, the Host Pool must reconcile the desired profile generation through a controlled host restart, then restore the remaining extensions and their bridge registrations. This is a profile-level operation and must be visible to Ferris lifecycle management. See [RSCode Source Audit](rscode-source-validation.md).

### 6.3 Contribution mapping

VS Code contributions are not all Ferris contributions. The adapter maps only semantics it can preserve.

| VS Code contribution | Initial mapping |
|---|---|
| Commands | Ferris command contribution, with invocation routed through VS Code RPC |
| Language configuration / grammars | BSH editor/language integration where supported |
| Language server | Managed external service or VS Code extension activation, depending on package |
| Tools / agent actions | No automatic mapping; explicit BSH adapter only |
| Views / TreeView | Workbench Bridge request stream and GUI adapter |
| Status bar | Workbench Bridge request stream and GUI adapter |
| Webview | Isolated webview surface, later phase |
| Debug / Notebook / Custom Editor | Unsupported until separate compatibility design |

The provider MUST preserve extension ownership and lifecycle for every registered contribution. RSCode's manifest scan also demonstrates that static contribution metadata can be projected before extension code starts; activation is required only for executable behavior. BSH should keep manifest projection separate from process activation. Revoking a Ferris activation lease must remove the corresponding BSH-side registrations and detach the extension from the active host profile safely.

### 6.4 No forced unification of UI contracts

Ferris declarative UI and Surface remain BSH-native contracts. VS Code Workbench APIs remain VS Code compatibility contracts. Shared presentation primitives may be reused, but API semantics, state models and lifecycle remain adapter-specific.

## 7. Runtime Host integration

The Runtime Host is the only authority for BSH execution and durable application state. Extension management and VS Code host supervision should be exposed to GUI/TUI through Host-owned operations and projections, not through direct access to the current in-process extension singleton.

The repository audit resolves the ownership question:

- The standalone Runtime Host already builds turns through `runtime::agent_exec::AgentExecutor` and the shared `caps` Agent assembly.
- Ferris installation is currently process-local through `extension::host::HOST`.
- The TUI uses `RuntimeClient` and the standalone Host. The GUI still has a local `Runner` path that builds Agents directly.

Accordingly, the target is to make Runtime Host the sole Ferris/VS Code execution authority and migrate GUI turn execution to the existing Application Contract. This is required to meet the single-runtime GUI/TUI goal; sharing code and files alone is not sufficient.

The implementation must decide, based on current source, whether to:
- move Ferris host ownership into the Runtime Host process;
- extract a host-neutral Ferris host service that can be owned by Runtime Host; or
- introduce a narrow Runtime Host service boundary while preserving the existing Ferris host adapter.

The preferred outcome is one Ferris management authority owned by Runtime Host. The migration must not create two active managers over the same store.

The Application Contract extension surface should be additive and typed. It should include operations equivalent to inspect/list/install/enable/disable/uninstall/retry and host diagnostics only where justified by existing product workflows. Mutations require idempotency, authorization, audit and explicit asynchronous operation status. Do not expose arbitrary filesystem paths or internal Rust types through the contract.

## 8. Failure and recovery model

- A package activation failure rolls back that package's registrations and does not leak a host reference.
- A shared host crash marks every member extension in that session degraded/failed, records the failure and allows policy-controlled restart.
- Restart reconstructs the host profile from installed package metadata and desired enablement state; it does not assume process memory survived.
- A single extension's deactivation failure must not terminate unrelated extensions in a shared host.
- An unresponsive host is terminated only by the Host Pool after a bounded graceful shutdown period.
- GUI/TUI disconnect does not implicitly uninstall extensions or stop a host still owned by Runtime Host.
- Host restart and package activation must be observable through durable lifecycle facts or a recoverable projection.

## 9. Compatibility strategy

Compatibility is per API family and per VS Code engine range, not one global percentage.

Each capability is marked:
- **Supported:** contract tests demonstrate expected semantics.
- **Partial:** the supported subset and deviations are documented.
- **Unsupported:** returns a stable, diagnosable error.
- **Experimental:** available behind an explicit feature/profile flag.

The compatibility profile records upstream host build/version, VS Code API target, protocol compatibility identifier and BSH adapter version. The upstream host and API target are pinned and upgraded deliberately.

## 10. Security invariants

1. VS Code extensions are untrusted executable code unless explicitly trusted.
2. A bridge API permission check does not sandbox Node.js code.
3. The process isolation boundary is OS-enforced and distinct from Ferris capability policy.
4. Host profiles with different trust levels or workspace scopes MUST be isolated.
5. Secrets are never injected into the general extension environment by default.
6. Workbench requests are bound to extension identity, host session, workspace, client/window and request correlation.
7. Every privileged operation is authorized at execution time and audited.
8. Package installation validates archive paths, sizes, file types and integrity before extraction.
9. Host process launch uses an allowlisted executable and sanitized environment; shell interpolation is prohibited.
10. Unsupported APIs fail closed where they imply privileged access.

See [VSIX and Security RFC](vscode-package-security.md).

## 11. Delivery phases

### Phase A — Feasibility and ownership proof

- Trace Ferris host creation, Agent build integration and Runtime Host startup.
- Prove Runtime Host can own one Ferris management authority.
- Prove one Node Extension Host can load a minimal unmodified VSIX.
- Prove a package runtime handle can share the host without owning its process lifetime.
- Verify bidirectional RPC and cancellation behavior.

### Phase B — Headless compatibility

- VSIX import and package metadata.
- Host Pool and process lifecycle.
- Extension activation and deactivation.
- Command registration and invocation.
- Workspace/configuration adapter.
- Crash recovery and diagnostics.

### Phase C — GUI Workbench

- Workbench Bridge.
- QuickPick, InputBox and notifications.
- TreeView and StatusBar.
- Document synchronization and editor APIs.
- GUI integration tests.

### Phase D — Broader ecosystem

- LSP and diagnostics completeness.
- Webview isolation.
- Debugging, testing, SCM and advanced editors.
- Marketplace source integration.
- TUI projection and remote host profiles.

## 12. Acceptance criteria

- No second Extension Manager or Agent Runtime is introduced.
- Ferris remains the package and lifecycle authority.
- Multiple VS Code extensions can share a compatible host session without cross-extension lifecycle corruption.
- A host crash is visible and recoverable.
- GUI and TUI observe the same extension state through the Runtime Host.
- VS Code RPC is not exposed as a BSH public protocol.
- A supported command extension can be installed, activated, invoked and disabled without modifying its VSIX payload.
- A denied bridge operation is rejected and audited.
- Unsupported APIs fail explicitly.
- Automated tests cover host sharing, package lifecycle, RPC ordering, cancellation, crash recovery and contribution cleanup.

## 13. Open questions / implementation gates

1. Which upstream Extension Host build and startup contract should be pinned? This must be proven against the selected RSCode/upstream source revision rather than inferred from the VS Code public API.
2. Can the selected host support multiple package runtime handles with reliable per-extension activation/deactivation? If not, define the narrowest safe restart boundary.
3. Which current Runtime Host process owns the Ferris store and policy after migration?
4. Does the current GPUI editor expose a stable document authority/version stream suitable for TextDocument synchronization?
5. What OS sandbox primitives are available and enforceable on macOS, Linux and Windows?
6. Which extension classes are in the first compatibility test corpus?

No implementation should begin until questions 1–4 have executable proof-of-concept results or an explicitly accepted limitation.

## 14. References

- [VS Code Extension API](https://code.visualstudio.com/api)
- [VS Code Extension Host architecture](https://code.visualstudio.com/api/advanced-topics/extension-host)
- [VS Code API reference](https://code.visualstudio.com/api/references/vscode-api)
- [VS Code source repository](https://github.com/microsoft/vscode)
- [BSH Extension Platform](../bsh-extension.md)
- [Ferris Framework](../ferris-framework.md)
- [Shared Runtime RFC](multi-interface-runtime.md)
