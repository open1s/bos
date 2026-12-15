# BSH VS Code Extension Compatibility — RFC Index

- **Status:** Draft set
- **Baseline:** `open1s/bos` `main` at `eb900d1b6060937d2e94e4e5d0f96779e17e9fde`
- **Decision:** Design review only; no implementation is authorized by these documents.

## Documents

1. [Extension Platform Integration](extension-platform-integration.md) — overall architecture, Ferris reuse, Runtime Host ownership, phases and acceptance.
2. [VS Code Extension Host](vscode-extension-host.md) — shared process/session model, package runtime handles, lifecycle and recovery.
3. [Workbench Bridge](vscode-workbench-bridge.md) — RPC boundary, GUI/TUI routing, editor synchronization and UI API mapping.
4. [VSIX Package and Security](vscode-package-security.md) — package import, identity, provenance, trust and process isolation.
5. [RSCode Source Audit](rscode-source-validation.md) — source-verified host launch, IPC/RPC, session routing, package lifecycle constraints and BSH porting milestones.

## Architecture decisions proposed for review

| ID | Proposed decision |
|---|---|
| EXT-ADR-001 | Ferris remains the only extension package and lifecycle authority. |
| EXT-ADR-002 | The upstream-compatible VS Code Extension Host is a compatibility runtime, not a BSH Agent Runtime. |
| EXT-ADR-003 | A Host Pool owns shared processes; package runtime handles own only extension membership leases. |
| EXT-ADR-004 | BSH Runtime Host owns extension execution supervision and durable extension state. |
| EXT-ADR-005 | VS Code RPC remains private to the compatibility subsystem. |
| EXT-ADR-006 | GPUI/TUI consume typed Workbench Bridge operations; neither exposes its UI framework to extensions. |
| EXT-ADR-007 | Ferris UI/Surface and VS Code Workbench APIs remain distinct contracts. |
| EXT-ADR-008 | Host sharing is constrained by workspace, trust and compatibility profile. |
| EXT-ADR-009 | Ferris capability policy and OS process isolation are separate security layers. |
| EXT-ADR-010 | VS Code API support is tracked per capability with explicit Supported/Partial/Unsupported/Experimental status. |

## Review gates

Before implementation approval, reviewers must resolve:

1. Pin the BSH upstream Extension Host revision and verify its launch contract, handshake and generated proxy table. RSCode 1.150.0 is now source-audited as a reference implementation.
2. Whether per-extension activation/deactivation is available without restarting a shared host.
3. Ownership migration from the current BSH application-process ExtensionHost to the standalone Runtime Host.
4. Current GPUI editor buffer authority, document versioning and incremental change stream.
5. Enforceable sandbox profiles for each supported OS.
6. Distribution and licensing requirements for Node and host artifacts.

## Suggested review order

1. Review the integration RFC and ownership boundaries.
2. Review host/session design against the pinned upstream source.
3. Review Workbench Bridge after the Runtime Host ownership model is accepted.
4. Review package/security policy before enabling third-party execution.
5. Convert accepted decisions into ADRs and user stories, each no larger than three working days.

## Scope discipline

The first proof of concept should be headless: import one minimal VSIX, start one compatible Extension Host, activate one extension, invoke one command and shut it down. Add shared-host behavior with two extensions next. GUI APIs and editor synchronization follow only after those tests pass.

Do not begin by building a marketplace, Webview renderer, complete TextEditor API or a generic plugin scripting framework.
