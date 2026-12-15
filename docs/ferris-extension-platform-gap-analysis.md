# Ferris Extension Platform Gap Analysis

- **Status:** Source-audited; implementation progress appended
- **Date:** 2026-12-15
- **Repository baseline:** `7052ca79f637a3d198091048063ddc6af33cea79`
- **Tracking:** [Issue #473](https://github.com/open1s/bos/issues/473)
- **Related architecture:** [VS Code Extension Integration](rfc/extension-platform-integration.md), [Extension Host](rfc/vscode-extension-host.md), [Workbench Bridge](rfc/vscode-workbench-bridge.md), [VSIX Security](rfc/vscode-package-security.md)

## 1. Executive assessment

Ferris already has a substantial host-neutral extension framework. It is not a greenfield project and should not be rewritten.

The existing foundation includes:

- `ferris-core`, `ferris-runtime`, and `ferris-sdk` separation; BSH consumes Ferris through the SDK facade.
- Manifest 2.0, package hashing/store, version history, migration, dependency/service resolution and lockfile support.
- An `ExtensionManager` with plan/apply/reload, runtime ownership, contribution leases, reverse-order shutdown and rollback of already-started activations on failed apply.
- Capability declarations, scoped grants, policy evaluation, audit, Ed25519 publisher signing/trust, quarantine and package provenance.
- Declarative, process, MCP, Extism, WebAssembly Component and Cordis JavaScript runtimes.
- Rust author SDK, JS/Python bindings, harnesses and package-host bindings.
- BSH host adapters for agent tools, commands, panels, prompts, contexts, skills, workflows and other contribution descriptors.
- A Git-backed package market and extension-management CLI.

However, the current implementation is best described as a **capability-oriented extension framework with several production foundations**, not yet a complete mature plugin ecosystem comparable to VS Code's authoring and compatibility experience.

The strategic direction is therefore additive:

1. Preserve Ferris as the only package, policy, lifecycle and contribution authority.
2. Keep native Ferris extensions first-class for BSH-specific capabilities.
3. Add an isolated VS Code compatibility runtime based on the pinned upstream Extension Host implementation.
4. Build a first-class TypeScript developer experience and compatibility test corpus.
5. Close security, lifecycle, GUI/TUI ownership and distribution gaps before claiming production maturity.

This document distinguishes shipped behavior from design targets. RFC text is not evidence that a feature is implemented.

## 2. Current capability inventory

Status meanings:

- **Implemented:** source and current public contract show the capability exists.
- **Partial:** a meaningful implementation exists, but integration, semantics or coverage are incomplete.
- **Design-only:** documented target or RFC exists; implementation is not established.
- **Missing:** no current implementation was found in this first-pass audit.
- **Needs verification:** source path or runtime behavior needs a deeper targeted audit before a claim is made.

| Area | Status | Current evidence | Assessment |
|---|---|---|---|
| Core/runtime/SDK separation | Implemented | `docs/ferris-framework.md`; `crates/ferris-core`, `ferris-runtime`, `ferris-sdk` | Preserve. BSH has one Ferris SDK dependency boundary. |
| Manifest 2.0 | Implemented | `crates/ferris-core/src/manifest_v2.rs`; `docs/bsh-extension.md` | Host-neutral package contract exists. |
| Package store/versioning | Implemented | `crates/ferris-core/src/package.rs` | Content-addressed package store, versions, active version, quarantine and data namespace. |
| Dependency/version resolution | Implemented | `crates/ferris-core/src/resolver.rs` | Includes backtracking behavior and a test for later constraints; do not redesign without evidence. |
| Extension plan/apply/reload | Implemented | `crates/ferris-core/src/manager.rs` | Activation ordering, leases and cleanup are present. |
| Activation identity/generations | Partial | `manager.rs`; [Cordis evolution RFC](ferris-cordis-evolution-rfc.md) | Current manager is package-centric; multi-scope activation and immutable generation semantics remain target work. |
| Capability policy/grants | Implemented | `crates/ferris-core/src/capability.rs`; BSH host adapter | Per-call, scoped policy exists for host-mediated operations. |
| OS process sandbox | Partial / critical gap | `docs/bsh-extension.md` §9; `ferris-runtime/src/process.rs` | Resource limits/watchdog exist in process runtime, but process/MCP children are explicitly not OS-sandboxed on any platform. Resource limits are not a sandbox. |
| Events and subscriptions | Implemented / needs conformance | `crates/ferris-core/src/events.rs` | Event bus and topic filters exist; audit lifecycle-owned subscription cleanup and typed schema evolution. |
| Configuration schema/defaults | Partial | Manifest 2.0 and CLI config commands | Schema/default declarations exist; verify live configuration change events, validation UX, scope precedence and runtime refresh semantics. |
| Extension private storage | Partial | package store data roots; runtime adapters | Namespaced storage is documented; verify consistent API coverage, quota, atomicity, migration and cleanup across every runtime. |
| Secrets API | Partial / security-sensitive | capability `secrets.read`; BSH vault integration references | Capability vocabulary exists; verify complete brokered API, scope, audit, rotation and non-inheritance across all runtime kinds. |
| Native contribution model | Implemented / partial by kind | `docs/bsh-extension.md`; BSH host adapters | Tools, commands, panels, prompts, contexts, skills and descriptors exist; lease parity must be proven for every kind. |
| Native dynamic surfaces | Partial | `ferris-core/src/surface/`; Dynamic UI RFC | Core contracts/engine exist; BSH surface host and some binding/action dispatch remain incomplete. |
| Rust SDK | Implemented | `crates/ferris-sdk`; `docs/ferris-sdk.md` | Public author API and TestHarness exist. |
| JavaScript/Python bindings | Partial | `crates/jsbos`, `crates/nbos`; `docs/ferris-bindings.md` | FFI authoring and host APIs exist; docs record missing host-command callbacks and caller-owned prompt/skill/context integration. |
| TypeScript-first SDK/tooling | Missing / partial | `jsbos` binding API; current `bsh ext new` | No complete VS Code-like TypeScript project generator, local extension development host, debugger and test workflow established. |
| CLI package lifecycle | Implemented | `crates/bsh/src/extension/cli.rs`; `docs/bsh-extension.md` | Validate, install, test, package, sign, trust, update, rollback and market commands exist. |
| CLI debug / live development | Missing / partial | CLI reference and guide | Hot reload is host-driven; docs explicitly say it is not a file watcher. No full debugger/attach workflow established. |
| Git-backed market | Implemented | `docs/bsh-extension.md` §5 | Useful baseline; not a dedicated registry service. |
| VSIX import | Design-only | VSIX Security RFC | No importer implementation established. |
| VS Code Extension Host | Design-only | Extension Host RFC; RSCode audit | No BSH runtime adapter/Host Pool implementation established. |
| VS Code Workbench API bridge | Design-only | Workbench Bridge RFC | Reverse request contract and GUI routing remain implementation work. |
| Editor API/document synchronization | Design-only / needs verification | Workbench Bridge RFC §6 | Must establish canonical buffer authority, document versions and incremental change stream before TextDocument/TextEditor APIs. |
| Webview/custom editor/notebook/debug UI | Design-only | Workbench Bridge RFC §7 | Requires separate security and lifecycle designs. |
| GUI/TUI shared extension authority | Partial / architecture migration | Runtime and extension host source map; shared-runtime RFC | Existing GUI local Runner and standalone Runtime Host ownership must be reconciled; do not assume they already share one live Ferris manager. |
| Cross-platform compatibility corpus | Missing / partial | Existing crate/extension tests | Runtime tests exist, but a VS Code API compatibility matrix and representative unmodified VSIX corpus are not established. |

## 3. Key architectural conclusions

### 3.1 Do not replace Ferris with VS Code

Ferris owns BSH-native concepts: Agent tools, model providers, skills, prompts, context, workflows, MCP integration, services, events, hooks and composable surfaces.

VS Code owns a different extension contract: activation events, commands, configuration, Workbench UI, editors, language features, debug adapters, tasks, SCM and webviews.

The two systems should meet through adapters and a unified contribution/lifecycle/policy layer. They must not be flattened into one API where semantics differ.

### 3.2 The VS Code Extension Host is a compatibility runtime, not the platform manager

A VS Code Extension Host is process/session-oriented and may host multiple extensions. Ferris is package/lifecycle-oriented.

The integration therefore needs:
- Ferris package record and VSIX metadata adapter.
- Shared Extension Host Pool owned by BSH Runtime Host.
- Per-package membership/activation handles.
- A private upstream-compatible RPC implementation.
- Workbench Bridge translating supported calls into BSH client operations.
- Ferris-owned contribution leases and policy/audit integration.

A package runtime must not terminate a process shared by other packages.

### 3.3 Security claims must be exact

Ferris capability checks only govern operations mediated by Ferris/BSH services. Arbitrary process, MCP, Cordis/Node and VS Code extension code can use the OS APIs available to their process.

The current normative guide explicitly states process and MCP children are not OS-sandboxed on any platform. The process runtime has resource-control mechanisms, but CPU/memory/file-descriptor limits do not establish filesystem, network or syscall isolation.

For third-party extensions, define and test OS-enforced profiles per platform. Where a platform cannot enforce the requested profile, fail closed or clearly downgrade the trust/security guarantee.

### 3.4 Developer experience is a first-class platform subsystem

The Rust SDK is useful for native Ferris extensions. JS/Python bindings are useful integration surfaces. Neither alone provides the complete extension-author experience expected by VS Code developers.

The target developer workflow should include:
- TypeScript types and stable Ferris/VS Code-compatible API packages.
- `ferris create` templates for native and VS Code-compatible extensions.
- Local development host and attach/debug.
- Unit and integration test harnesses.
- API/host compatibility validation.
- VSIX and native Ferris package build/packaging.
- Documentation, examples and publish/registry workflow.

Reuse upstream VS Code tooling wherever its semantics and license permit; do not recreate a parallel debugger or TypeScript language service.

## 4. RSCode reuse map

| RSCode capability | Ferris/BSH integration point | Required work |
|---|---|---|
| Pinned upstream Extension Host bootstrap | `ferris-runtime` VS Code runtime adapter | Reproducible build, source pin, patch ledger and supply-chain verification |
| Extension Host process/session | BSH Runtime Host Host Pool | Process supervision, host profiles, membership leases and recovery |
| Upstream RPC framing/proxies | Private VS Code compatibility subsystem | Generate/derive proxy identities from pinned upstream source; no handwritten stale proxy table |
| Extension activation semantics | Ferris package runtime adapter | Activation event translation and package lifecycle reconciliation |
| MainThread services | Workbench Bridge | Implement supported API families with typed contracts |
| HostSync/editor state queue | BSH document service and GUI | Ordered updates, UTF-16 boundary conversion, version barriers |
| VS Code extension manifest/contributions | VSIX importer + Ferris contribution adapter | Preserve original manifest; map only supported semantics |
| Extension development host | Ferris CLI/dev tooling | Launch, debug, test and inspect extension host locally |
| Upstream tests and fixtures | Ferris compatibility CI | Pin API target and run representative extension conformance suite |

RSCode source audit baseline: `741b11c6f10106bfdd17699fcea16f883bec80c7`. RSCode is an implementation reference; the Microsoft VS Code source revision and its extension-host contracts must also be pinned for every compatibility release.

## 5. Recommended target architecture

```text
                  Ferris Extension Platform
       Package / Manifest / Resolver / Lifecycle / Policy
                 Contribution Registry / Leases
                           |
              +------------+-------------+
              |                          |
       Native Ferris Runtime      VS Code Compatibility
       Rust / WASM / Process      VSIX / Extension Host
       MCP / Cordis               Node / Upstream RPC
              |                          |
              +------------+-------------+
                           |
               BSH Runtime Host Authority
           Store / Supervision / Audit / Recovery
                           |
                 Workbench Bridge Contract
                    /               \
                  GUI               TUI
             GPUI presentation   explicit capability
             editor/workspace    support or unsupported
```

The unified layer owns package identity, desired enablement, activation state, contribution ownership, policy and audit. Runtime adapters own runtime-specific execution details. BSH clients own presentation and interaction.

## 6. Delivery plan

Every implementation story should be independently reviewable and no larger than three working days.

| Order | Story | Estimate | Exit criteria |
|---|---|---:|---|
| 1 | Ferris Core lifecycle conformance audit | 2d | Activation identity, replacement, rollback and lease invariants documented and tested |
| 2 | Contribution-kind lease conformance matrix | 2d | Every registered kind has owner attribution and deterministic revoke tests |
| 3 | Configuration/storage/secrets API audit | 2d | Scope, quota, schema, migration, authorization and audit behavior documented |
| 4 | Runtime security profile matrix | 2d | macOS/Linux/Windows capabilities and fail-closed behavior defined |
| 5 | TypeScript SDK and authoring contract RFC | 2d | API package, project shape, lifecycle and compatibility boundaries decided |
| 6 | TypeScript scaffold and CLI prototype | 3d | Create, build, validate and run a minimal extension |
| 7 | Local extension development/debug workflow | 3d | Attach/debug and deterministic test host demonstrated |
| 8 | VS Code Extension Host PoC | 3d | Existing [#470](https://github.com/open1s/bos/issues/470) |
| 9 | Reverse Workbench contract | 2d | Existing [#471](https://github.com/open1s/bos/issues/471) |
| 10 | VSIX importer | 3d | Safe archive validation, immutable payload, provenance and atomic Ferris install |
| 11 | VS Code Host Pool and membership | 3d | Two fixture extensions share a profile without lifecycle corruption |
| 12 | Initial Workbench API group | 3d per group | Commands + notifications + QuickPick/InputBox with correlation, timeout and cleanup |
| 13 | Editor synchronization contract | 3d | Canonical document authority and versioned change stream proven before editor API implementation |
| 14 | Compatibility corpus and CI | 3d | Per-API Supported/Partial/Unsupported results pinned to upstream version |

Do not begin Webview, notebooks, custom editors, full Debug API or a marketplace service before the preceding host, security and lifecycle gates pass.

## 7. Priority decisions

1. **Keep Ferris Native-First, VS Code-Compatible.** Native BSH capabilities remain first-class; VS Code compatibility is an adapter runtime.
2. **One manager, one policy authority, one contribution registry.** No parallel VS Code extension manager.
3. **Separate package lifecycle from host process lifecycle.** Host Pool membership is not package ownership of the process.
4. **Treat TypeScript developer experience as a core deliverable.** A mature runtime without create/debug/test/package workflows is not a mature ecosystem.
5. **Security before broad distribution.** Do not run arbitrary third-party code under a misleading sandbox claim.
6. **Compatibility is versioned and measurable.** Every API family has explicit support status and executable tests.

## 8. Verification status and limitations

This is a source/document audit against the stated repository baseline. It is not a claim that the workspace was built or tests were run during this audit.

The repository's extension specification reports a green baseline for Ferris core/runtime/SDK/BSH extension tests and the independence/conformance scripts at its documented revision. Those reported counts should be re-run against the exact commit used for each implementation PR.

Remaining audits should focus on storage/secret brokers, runtime-specific host imports, OS sandbox enforcement and cross-platform API compatibility. The publication-root and GUI projection work above is now implemented; reopen it only when test evidence identifies a regression.


## 9. Implementation update — 2026-12-15

The original gap inventory above was written before the December 15 publication-root integration. The following changes are now merged into `main`:

| Area | Merged work | Result |
|---|---|---|
| Generation lifecycle | [#501](https://github.com/open1s/bos/pull/501), [#502](https://github.com/open1s/bos/pull/502), [#504](https://github.com/open1s/bos/pull/504) | Manager-backed contributions are staged by exact GenerationId, batch-published, retired with request/call drain protection, and can be suspended/resumed without removing command/panel surfaces. |
| Agent request consistency | [#505](https://github.com/open1s/bos/pull/505) | One immutable contribution view is pinned across the complete logical Agent turn, including provider iterations and cached-engine paths. |
| GUI publication | [#506](https://github.com/open1s/bos/pull/506) | Full command and panel descriptors are projected from the persistent root; panel operations acquire generation leases and reauthorize current tool capabilities. |
| Sink cleanup | [#507](https://github.com/open1s/bos/pull/507) | Duplicate generation-aware sink declarations and an invalid obsolete lease accessor were removed. |
| Integration coverage | [#509](https://github.com/open1s/bos/pull/509) | A host-level test checks one manager batch/revision, Agent view parity and GUI command/panel projection parity. |
| CI coverage | [#510](https://github.com/open1s/bos/pull/510) | The release gate now runs the Ferris extension and GUI panel test filters and rustfmt checks. The first post-merge runs were still queued at the time of this update. |

These merges close the earlier gaps around manager staging, generation identity, request pinning and GUI publication. They do not close the OS sandbox gap: the current Process Runtime still executes Node/Python processes without a complete OS-enforced sandbox.

### Updated next steps

1. **Story 5 — TypeScript SDK and authoring contract (2d):** RFC tracked by [#511](https://github.com/open1s/bos/issues/511), proposed in [ferris-typescript-extension-sdk.md](rfc/ferris-typescript-extension-sdk.md). It reuses the existing Process Runtime protocol and keeps native Ferris TypeScript separate from VS Code compatibility.
2. **Story 6 — TypeScript scaffold and CLI prototype (3d):** `bsh ext new --template typescript`, build, validate and run a minimal process extension.
3. **Story 7 — Local development/debug workflow (3d):** watch/rebuild, atomic generation reload, deterministic test host and Node inspector attach.
4. **Separate VS Code Extension Host PoC:** continue only after the native authoring path is stable; preserve the upstream VS Code host boundary.

The TypeScript SDK is not a security boundary. Until the Process Runtime has OS-enforced sandboxing, native TypeScript extensions require an explicit process-execution trust decision and must not be described as sandboxed.
