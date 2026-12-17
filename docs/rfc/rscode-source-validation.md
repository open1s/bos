# RSCode Source Audit: VS Code Extension Host Compatibility

- **Status:** Source-verified research note
- **Audited repository:** https://github.com/rokartur/rscode
- **Audited revision:** `741b11c6f10106bfdd17699fcea16f883bec80c7` (2026-12-14)
- **Upstream baseline:** Visual Studio Code `1.150.0`
- **Primary source files:** `ARCHITECTURE.md`, `docs/extension-host.md`, `native/crates/exthost/src/{lib.rs,frame.rs,rpc.rs,session.rs}`, `native/crates/app/src/{host_sync.rs,main_thread.rs,main_thread_commands.rs}`, `port/tools/build-exthost`
- **Purpose:** Replace assumptions in the BSH VS Code compatibility RFCs with observed implementation facts. This note is research, not authorization to port RSCode wholesale.

## 1. Executive conclusion

RSCode is a native Rust/GPUI workbench that preserves the upstream VS Code extension runtime. Its architecture has three reusable ideas for BSH:

1. **Keep the upstream Extension Host.** Build the upstream host code from a pinned VS Code source checkout, apply a small, explicit patch set, and bundle it as a separate JavaScript process.
2. **Implement the opposite end of the upstream protocol.** The native workbench acts as VS Code's MainThread counterpart; the Extension Host remains responsible for extension JavaScript and VS Code extension-side objects.
3. **Keep process/session ownership separate from package metadata and UI state.** The host process is supervised independently, while the native app owns extension scanning, contribution projection, request routing and presentation.

The important limitation is lifecycle: in the audited RSCode implementation, an extension whose activation has started is excluded from the live `$deltaExtensions` removal set. A Ferris package runtime cannot assume that `shutdown()` means an activated VS Code extension can be unloaded independently while other extensions continue in the same process. BSH must use a profile-level restart boundary for such changes, unless a future pinned upstream implementation proves safe per-extension deactivation.

## 2. Build and runtime composition

RSCode does not maintain a forked, edited copy of the VS Code source tree:

- `upstream/` is a checkout of the VS Code `1.150.0` tag.
- `port/tools/build-exthost` copies upstream `src/` into a generated build directory.
- The build applies sorted `port/patches/src-*.patch` patches to that copy.
- It injects the upstream and RSCode-overlaid `product.json` plus upstream `package.json`.
- Bun bundles the Extension Host entry into `out-exthost/bootstrap-exthost.js`; dependencies remain external.
- The native app and Extension Host are separate processes. The host uses Bun 1.4.5 by default; `--node` runs the same bundle on Node as a comparison/control path.

The bootstrap patch sets the product/package/file-root globals, removes global Node module lookup paths, then imports upstream `vs/workbench/api/node/extensionHostProcess.js`.

**BSH implication:** use an upstream source pin plus a reproducible patch/bundle step. Do not copy the whole RSCode editor/workbench implementation into BSH. The reusable unit is the Extension Host bundle and its protocol contract. Keep each patch narrow, justified, version-pinned and covered by a regression test.

## 3. Process launch and handshake

The audited Rust `ExtensionHost::start` implementation:

1. Creates a local IPC endpoint: Unix domain socket on Unix-like systems, named pipe on Windows.
2. Starts the configured JavaScript runtime with the generated bootstrap entry.
3. Supplies `VSCODE_EXTHOST_IPC_HOOK`, `VSCODE_HANDLES_UNCAUGHT_ERRORS`, `DO_NOT_TRACK`, plus explicit extra environment variables.
4. Passes `--skipWorkspaceStorageLock`.
5. Waits up to 30 seconds for the Extension Host to connect.
6. Completes the upstream handshake: host sends `Ready`; native parent sends `IExtensionHostInitData`; host sends `Initialized`.

The upstream host's `Terminate` message asks it to deactivate extensions (the host-side shutdown path is bounded). However, RSCode's current Rust `Drop` implementation sends `Terminate` and immediately calls `child.kill()` followed by `wait()`; it does not demonstrate a graceful-exit wait in the parent supervisor. BSH should improve this boundary: send `Terminate`, wait for clean process exit up to a configured deadline, then force-kill only if the deadline expires.

RSCode uses one Extension Host process per workbench window. The process is not one process per extension.

**BSH implication:** host launch, handshake, process exit and restart belong to a supervisor owned by the BSH Runtime Host. GUI code must never synchronously wait for the child process. A host profile should include a workbench/window identity in addition to workspace and trust identity when its API state includes window/editor/tab state.

## 4. IPC framing and RPC

RSCode ports two upstream wire layers rather than inventing JSON-RPC:

### 4.1 Persistent framing

The transport is a Unix socket or Windows named pipe. The upstream `PersistentProtocol` frame header is 13 bytes:

| Field | Size | Encoding |
|---|---:|---|
| Message type | 1 byte | unsigned |
| Sequence id | 4 bytes | big-endian |
| Acknowledgement id | 4 bytes | big-endian |
| Payload length | 4 bytes | big-endian |
| Payload | variable | raw bytes |

The reader accumulates partial socket reads, yields complete frames, tracks sequence/ack values and handles keepalive/control frame types.

### 4.2 Extension Host RPC

The inner `rpcProtocol.ts` message begins with a message-type byte and a 32-bit big-endian request id. Request messages then carry a proxy id, method name and arguments. The implementation supports requests, cancellation, acknowledgements, success/error replies, JSON arguments and binary/mixed-buffer arguments.

Proxy identifiers are numeric on the wire. RSCode generates the ordered Rust proxy-name table from upstream `src/vs/workbench/api/common/extHost.protocol.ts`; at the audited revision the generated table has 172 entries. This generator must run and its output must be reviewed whenever the upstream VS Code version changes.

**BSH implication:** do not expose VS Code proxy ids or message names as public BSH commands. Keep a private protocol adapter that is version-coupled to the pinned host. Do not substitute generic JSON-RPC or BSH's existing process-runtime protocol; they are different wire contracts.

## 5. Session threading and MainThread routing

RSCode separates the GPUI main thread from an `exthost-session` thread:

- The GPUI thread owns the workbench and window state.
- The session thread owns the Extension Host session and pumps incoming protocol messages.
- Work from the workbench, file watchers or search is queued and wakes the session thread.

Incoming Extension Host requests are routed in three ways:

1. **Session-local handling:** requests that need no window state, such as filesystem, settings, storage, secrets and workspace search.
2. **Blocking workbench handling:** operations that require the exact current editor/document state. The session waits for the workbench response; handlers must remain short and must not wait for another Extension Host response.
3. **Forwarded asynchronous handling:** most workbench contributions and services (commands, language features, webviews, debug, SCM, terminals and tree views) are forwarded to the app and answered later.

The app's `HostSync` is the only outgoing door to the Extension Host. Document/editor/tab state changes, requests and activation events share one ordered queue. This preserves the invariant that the host sees a document-open or edit notification before a later request/reply that depends on it.

The bridge converts character offsets in the Rust side to UTF-16 code units at the VS Code boundary. This conversion is not scattered across editor code.

**BSH implication:** build a typed Workbench Bridge with explicit session-thread routing. Preserve a single ordered outbound queue per session. Treat document version barriers and UTF-16 conversion as protocol-boundary responsibilities. Do not let extension RPC callbacks access GPUI state directly.

## 6. Extension discovery, contributions and activation

RSCode scans extension directories and parses `package.json` into extension descriptions before starting extension code. The workbench can therefore build menus, keybindings, settings, languages, grammars, themes and views from manifest contributions without a running Extension Host. The process is needed when extension JavaScript must execute.

The session sends initialization data containing the workspace, configuration and extension descriptions, then starts the host. Activation is driven by activation events and extension-service RPC.

RSCode's `Session::delta_extensions` supports adding and removing extension descriptions through upstream `$deltaExtensions`. However, `applicable_delta` filters removal candidates to extensions whose activation has **not** started. Once activation has started, that extension is not removed by this live-delta path. The process-level `Terminate` path is what gives the host an opportunity to deactivate all loaded extensions.

This is the most important lifecycle constraint for the BSH adapter.

### 6.1 Ferris mapping

BSH's Ferris `Runtime` is package-scoped: `start`, `invoke`, `shutdown`. Ferris `ExtensionManager::reload` calls `shutdown` for a removed or superseded package activation and retains unchanged package activations.

A VS Code Host Session is process-scoped and can load many extensions. Therefore:

- A per-package Ferris runtime adapter should hold a **membership lease**, not own the child process.
- `start` joins a compatible Host Session and requests activation.
- `invoke` routes a supported Ferris contribution to the owning extension through the private RPC bridge.
- `shutdown` revokes the package's BSH contribution leases and asks the supervisor to remove that package from the desired host profile.
- If the extension has already activated and cannot be safely unloaded in-process, the supervisor must reconcile the profile through a host restart. The restart must reactivate the remaining desired extensions and preserve their runtime handles/registrations, or fail the profile transition visibly and atomically.

A plain reference-count decrement that leaves the extension's JavaScript running is **not** a valid implementation of Ferris shutdown semantics.

### 6.2 Profile identity and generation

Use stable profile identity for the security and UI context (workspace, workbench/window, host build, runtime, trust/sandbox policy). Track the enabled extension set as a **profile generation**, not as part of the stable profile key. A package-set change creates a new desired generation.

Do not assume blue/green host replacement is safe if two hosts would share extension global/workspace storage or other exclusive resources. Prove storage isolation first. The initial implementation may use a controlled stop/restart/replay sequence with bounded downtime. A staged replacement is preferable only when its storage and side-effect semantics are isolated.

## 7. Package install and security boundaries

RSCode has native extension scanning and VSIX management. Its importer reads the VSIX archive and manifest, validates VS Code engine compatibility and the gallery identity/version where applicable, extracts into a controlled extension directory and updates the extension profile. It also has package-signature checks for its supported source path.

This does not make arbitrary extension JavaScript safe. Microsoft's extension runtime security guidance states that extensions have the same permissions as the editor process, including file, network and process access. RSCode's narrow UNC path guard and inert telemetry modules are not an OS sandbox.

**BSH implication:** retain the security RFC's distinction between Ferris capability authorization and OS-enforced process isolation. Never claim that bridge mediation alone confines a VSIX. Do not inherit BSH secrets or the complete parent environment.

## 8. BSH repository topology audit

This section records the BSH integration points verified against `main` at commit `e06b39ca2b6a990eb4744264b8e23164ccdb651a`.

### 8.1 What already exists

- `crates/bsh/src/runtime/agent_exec.rs` defines `AgentExecutor`; its `build` method calls the same `caps::build_agent_for_session_with_subagents_jobs_and_review` assembly used by the desktop.
- `crates/bsh/src/runtime/host.rs` constructs `AgentExecutor` for the standalone Runtime Host. `crates/bsh/src/runtime/client.rs` is the client connection used by `bsh tui`.
- `crates/bsh/src/caps.rs` installs Ferris extensions during Agent construction through `crate::extension::install_with_fibers`.
- `crates/bsh/src/extension/host.rs` owns a process-global `HOST: OnceLock<Mutex<Option<ExtensionHost>>>`. The manager is therefore local to whichever BSH process constructs the Agent.
- The GUI turn path in `crates/bsh/src/ui/shell.rs` (`spawn_turn`) constructs the Agent directly and starts the window `Runner`. The TUI path instead talks to the standalone Runtime Host through `RuntimeClient` and `AgentExecutor`.
- Both interfaces share Agent construction code and `runtime::turn_core::run_turn`, and they share the session/history data model, but they do **not** currently share one live Agent process or one process-global Ferris ExtensionHost instance.

### 8.2 Architectural consequence

Do not describe the current GUI and TUI as already sharing one live Runtime Host. They share substantial application logic and durable state, but the GUI still owns a local Runner/Agent build while the TUI uses the standalone Host process. Each process can therefore create its own process-global Ferris ExtensionHost.

For the requested single-runtime target, the desired topology is:

```text
BSH GUI ─┐
         ├── RuntimeClient / Application Contract ── BSH Runtime Host
BSH TUI ─┘                                            ├── Ferris ExtensionManager
                                                     ├── VS Code Host Pool
                                                     └── VS Code Extension Host child process(es)
```

The Runtime Host should own the Ferris manager and VS Code Host Pool. The GUI remains the owner of GPUI windows and editor state. When a VS Code extension invokes a window-bound API (QuickPick, InputBox, Webview, editor/document operation), the Runtime Host must route a typed request to the owning GUI client and correlate the response. The current `ServerFrame` is Host-to-client event/response oriented; it does not yet define a general correlated Workbench request/response channel. This is an explicit contract extension, not something to smuggle through ordinary activity events.

### 8.3 Migration constraint

The headless Extension Host PoC can be developed and tested inside the existing BSH workspace without moving the GUI Runner. But claiming a single shared VS Code extension session for GUI and TUI requires a separate migration of GUI turn execution to `RuntimeClient` / Runtime Host, or an equivalent shared execution authority. Avoid running two Ferris managers against the same extension store with independent mutable state and claiming that this satisfies the shared-runtime requirement.

The migration must preserve the existing GUI's streaming, cancellation, approval, tool-call, reasoning, image, review, goal and progress semantics. Window-bound extension APIs need an explicit GUI client identity and reverse RPC channel; TUI should reject or report unsupported UI capabilities instead of silently pretending they succeeded.

## 9. Compatibility scope and gaps

The audited RSCode implementation is a desktop/native workbench with a local JavaScript Extension Host. It is not evidence that the web Worker extension host or the remote extension host is already integrated.

The official VS Code architecture distinguishes local Node.js, web Worker and remote Node.js extension hosts, and uses `extensionKind` to select placement. BSH should scope the first milestone to local desktop Node-compatible extensions. Web-only extensions, remote/workspace extension placement and remote hosts require separate runtime profiles and contracts.

## 10. Porting plan for BSH

### Milestone 0 — Pin and prove the host (1–3 days)

- Select and pin one VS Code release/source commit.
- Build the unmodified upstream Extension Host on the chosen supported JS runtime.
- Start it from a minimal Rust supervisor.
- Complete Ready/init/Initialized handshake.
- Verify process exit and graceful Terminate.
- Record runtime and platform compatibility.

### Milestone 1 — Protocol seam (1–3 days)

- Implement framing and RPC compatibility from upstream source.
- Generate proxy identifiers from the pinned `extHost.protocol.ts`.
- Test both directions, cancellation, binary arguments, malformed frames and ordering.
- Add a headless probe similar to RSCode's `exthost-probe`.

### Milestone 2 — Ferris membership and lifecycle (1–3 days)

- Add a shared Host Pool owned by Runtime Host.
- Add a VS Code Ferris runtime adapter whose shutdown is lease-based.
- Prove two extensions share one process.
- Disable one already-activated extension and prove the profile restart removes it while restoring the remaining extension.
- Ensure failed transitions roll back BSH contributions and report host health.

### Milestone 3 — Headless Workbench Bridge (1–3 days)

- Parse extension metadata independently of activation.
- Route command registration/invocation through typed handlers.
- Implement extension-scoped storage/configuration and workspace context.
- Add crash/restart and stale-request tests.

### Milestone 4 — GUI API subset (1–3 days)

- Route notifications, QuickPick, InputBox and progress to GPUI.
- Add status bar and TreeView after lifecycle/resource cleanup is tested.
- Bind every request to extension, session, workspace and owning window.
- Keep TUI behavior explicitly capability-limited.

### Milestone 5 — Editor API (separate gate)

Only start after BSH has a canonical document model, monotonic document version, incremental change stream, dirty/save semantics and UTF-16 boundary conversion tests.

### 10.1 MainThread completeness gate (implemented)

Milestone 3 is implemented in `crates/ferris-runtime/src/vscode/`. The hard part
is not answering the requests an extension sends on the happy path; it is
noticing the ones nothing answers. A dropped `MainThread` request leaves an
unresolved promise inside the extension host, which surfaces much later as an
extension that "activated but did nothing".

The gate has three parts, all in the crate:

- `tools/vscode-mainthread-audit.py` reads the pinned host bundle
  (`bootstrap-exthost.js`), recovers the numeric proxy table from `MainContext`,
  and extracts every `$method` the bundle calls on a `MainThread*` proxy. It
  follows constructor-injected proxy fields, aliases and superclass fields. A
  small `MANUAL_SURFACE` table records the remaining calls made through dynamic
  authentication-provider construction and a helper-function proxy argument.
  Passing `--implemented <files>` reports the delta against the Rust handlers,
  `--json` emits machine-readable output, and `--fixture` writes the recorded
  surface including that manual table.
- `tests/fixtures/vscode-mainthread-surface.txt` is that recorded surface: one
  `id proxy $method` line per request, with `#` comments for provenance.
- `src/vscode/protocol.rs` holds `MAIN_THREAD_PROXIES` (the pinned id table) and
  `OUT_OF_SCOPE`, a declared per-proxy policy that answers registrations,
  dismisses prompts, returns empty enumerations, or refuses work this runtime
  cannot perform with a typed error naming the reason.

`Session::unanswered` is the only fallback, and it answers from that table. A
method that is neither handled nor declared logs `unhandled MainThread request`
and is reported by `every_recorded_method_is_answered_or_declared`. Tests also
reject a declaration that has since grown a real handler, a declaration the
pinned host never calls, and a method declared twice, so the table cannot rot
into decoration.

The catalog the host receives is not only the active package: it scans
`<app-root>/extensions/*/package.json` as built-ins (`isBuiltin: true`), scans
sibling user extensions beside the package, synthesizes the
`vscode.github-authentication` stub when the app does not ship it, and appends
the active package. `myExtensions` is the dependency closure over that catalog,
configuration defaults are aggregated across every catalog extension's
`contributes.configuration`, and activation events are emitted for every
catalog extension that has code (`main` or `browser`), including commands,
language configurations and views read from `contributes`. A package with a
`browser` entry and no `main` is accepted. Workspace queries include
`$checkExists` (glob matching against the workspace) and
`$getWorkspaceFolderLocations`; `<view-id>.focus` commands are accepted as
no-ops because no workbench view is rendered.

Because proxies injected through constructor parameters are invisible to static
analysis, the integration test is the authoritative check: it activates a real
extension and asserts every request the host actually sent is in the fixture.
New methods found that way are appended by hand, which keeps the fixture a
reviewed record rather than a generated dump. Re-run with:

```bash
FERRIS_VSCODE_TEST_PATH=~/.vscode/extensions/<publisher>.<name>-<version> \
FERRIS_VSCODE_TEST_WORKSPACE=$PWD \
  cargo test -p ferris-runtime activates_a_real_vscode_extension -- --nocapture
```

`visualjj` 0.38.1 (darwin-arm64) is the reference extension: it exercises
commands, configuration, context keys, secrets, the filesystem and the SCM
surface in one activation.

### 10.2 Implemented state and declared limits

The runtime is headless; it hosts the real extension host and answers the
MainThread side without a VS Code workbench window, renderer or OS shell. The
split between state-backed handlers and declared policy is therefore explicit:

- **State-backed handlers:** workspace data and folders, configuration
  get/update with aggregated defaults, `$checkExists`, extension storage,
  secret storage, document/editor state, virtual document content providers,
  text and file search over the local filesystem, workspace edits, diagnostics,
  commands and contributed-command execution; workspace file opens from
  `vscode.open`, `vscode.openWith` and `vscode.window.showTextDocument` are
  queued as `EditorOpen` for the host shell (BSH opens them as Files tabs),
  while comparisons are queued as `EditorDiff` for its comparison pane;
  context keys and `when` clauses,
  webview panels/views including the page/message bridge, SCM registration and
  input state, status bar/output/logger logging, clipboard, editor-tab state,
  dialogs that honestly report cancellation, progress notifications, quick
  pick/input cancellation, terminal registration notifications, testing profile
  registration, GitHub authentication through the local `gh` session, and
  extension lock requests.
- **Accepted or defaulted policy:** provider registrations for language
  features, tree views, comments, timeline, chat/agents/sessions, MCP
  collections, debug adapters/configurations, notebook kernels, speech,
  decoration/custom editor providers, tunnel/managed-socket ports and remote
  agent hosts. Extensions activate and their promises resolve, but the runtime
  owns no matching view or engine, so the registration is never queried.
- **Refused with a typed RPC error:** interactive sign-in/URI prompts, debug
  session start/stop and custom adapter requests, dropped/pasted
  `LanguageFeatures` file data, tree-view reveal/drop data, notebook
  open/save/create/execution, task execution, test runs and coverage, chat
  artifact automations, GitHub API client calls, browser tabs/CDP sessions,
  tunnels/browser tunnel proxy, MCP server connections, AI model/tool
  invocation and embedding computation.

Known boundaries relative to RSCode: there is no editor/workbench renderer, so
UI-facing provider registrations are accepted but not displayed; BSH consumes
the `EditorOpen` and `EditorDiff` queues, but opens outside the workspace or on
virtual schemes are logged and skipped rather than turned into invented
workspace tabs, and workbench-only commands without a BSH surface (such as
`_open.mergeEditor`) are accepted as no-ops; there is no
debug adapter, task runner, test runner, notebook host, remote extension host
or web Worker host; GitHub API requests are refused rather than proxied; and
the transport uses a Unix domain socket (`UnixListener`/`UnixStream`), not a
Windows named pipe. Live `$deltaExtensions` profile replacement is not
implemented either: the host owns one catalog for the session lifetime.

### 10.3 Real-extension validation

`tools/vscode-extension-smoke.sh` runs the live activation test once per
installed extension and reports activation, command outcome, unhandled
MainThread requests and unrecorded requests. Extensions without a contributed
command are still activated and checked against the completeness gate.

Running it against the 105 extensions under `~/.vscode/extensions` (with
`FERRIS_VSCODE_TEST_WORKSPACE` set to the repository root) produced:

- **103 activated** with `0` unhandled and `0` unrecorded MainThread requests.
- **11 command errors**, all from commands that expect editor state or
  arguments; those are recorded separately and do not fail the gate.
- **2 activation failures caused by extension-side guards, not protocol gaps:**
  `ms-vscode.cpp-devtools-0.9.3` refuses to activate outside Microsoft-branded
  VS Code, and `kangping.protobuf-1.1.6` dereferences
  `vscode.window.activeTextEditor.document` while its module initializes, which
  is undefined in a headless session with no open editor. Both still had every
  MainThread request they sent answered or declared (`0` unhandled, `0`
  unrecorded).

A smoke pass over built-in extensions from the pinned RSCode app activated
`git` (including its `vscode.git-base` dependency), `ipynb`,
`markdown-language-features`, `typescript-language-features` and
`references-view` with `0` unhandled and `0` unrecorded requests. The built-in
`github` extension failed activation because it imports the app-only
`@vscode/internal-github` module, which the standalone extension host does not
provide.

The VisualJJ 0.38.1 webview context-menu flow behind the "Open File" report
was also exercised end to end. `/menu` resolved the contributed
`webview/context` item `visualjj.file.open-file`; `/command` invoked it; the
page's `platform/openFile` message made VisualJJ call `vscode.open`, which the
host rewrote to `_workbench.open`; the runtime answered it and queued
`EditorOpen { path: "Cargo.toml", in_workspace: true }`. The gated test
`visualjj_open_file_reaches_the_host_queue_when_a_path_and_workspace_are_given`
reproduces that flow with:

```bash
FERRIS_VSCODE_TEST_PATH=~/.vscode/extensions/visualjj.visualjj-0.38.1-darwin-arm64 \
FERRIS_VSCODE_TEST_WORKSPACE=$PWD \
  cargo test -p ferris-runtime visualjj_open_file_reaches_the_host_queue -- --nocapture
```

The BSH test `an_extension_file_open_lands_in_the_files_pane` drains that queue
into an `extension-open.txt` Files tab and confirms a non-workspace request is
ignored.

## 11. Source references

- RSCode repository: https://github.com/rokartur/rscode
- Audited commit: https://github.com/rokartur/rscode/commit/741b11c6f10106bfdd17699fcea16f883bec80c7
- RSCode Extension Host guide: https://github.com/rokartur/rscode/blob/741b11c6f10106bfdd17699fcea16f883bec80c7/docs/extension-host.md
- RSCode architecture: https://github.com/rokartur/rscode/blob/741b11c6f10106bfdd17699fcea16f883bec80c7/ARCHITECTURE.md
- Host launcher: https://github.com/rokartur/rscode/blob/741b11c6f10106bfdd17699fcea16f883bec80c7/native/crates/exthost/src/lib.rs
- Frame codec: https://github.com/rokartur/rscode/blob/741b11c6f10106bfdd17699fcea16f883bec80c7/native/crates/exthost/src/frame.rs
- RPC codec: https://github.com/rokartur/rscode/blob/741b11c6f10106bfdd17699fcea16f883bec80c7/native/crates/exthost/src/rpc.rs
- Session lifecycle: https://github.com/rokartur/rscode/blob/741b11c6f10106bfdd17699fcea16f883bec80c7/native/crates/exthost/src/session.rs
- Host bundle build: https://github.com/rokartur/rscode/blob/741b11c6f10106bfdd17699fcea16f883bec80c7/port/tools/build-exthost
- Official VS Code Extension Host architecture: https://code.visualstudio.com/api/advanced-topics/extension-host
- Official VS Code extension runtime security: https://code.visualstudio.com/docs/configure/extensions/extension-runtime-security
- Official extension anatomy and activation/deactivation: https://code.visualstudio.com/api/get-started/extension-anatomy
