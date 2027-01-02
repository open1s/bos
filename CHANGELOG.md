# Changelog

## v4.1.60 (2027-01-02)

- **Sidebar typography.** Add a sidebar font-size setting with installed-font
  pickers, and scale the sidebar type with the content font size.
- **Session activity signals.** Redesign the running-session indicator with a
  neon glow and halo animation, and surface unread session completions in the
  sidebar with completion metadata preserved across restarts.
- **Workspace warnings.** Warn once per missing session workspace.
- **Decision runtime.** Fix bash handling in decision.

## v4.1.59 (2027-01-01)

- **Compact runtime context.** Auto-injected runtime context now carries only the
  current working directory and host operating system/architecture, removing
  workspace layout, sandbox, permission, approval, preset, delegation and
  host-policy text from the snapshot.
- **Accurate context meter.** The system-prompt bucket now counts the assembled
  persona and the latest turn's injected runtime, time and instruction context,
  instead of pricing only the configured static prompt.
- **Tighter prompts.** Tool guidance and shipped preset personas are rewritten
  with explicit rules for tool-first shell use, mail routing, delegation waves,
  and action-first reporting.

## v4.1.58 (2027-01-01)

- **Decision Intelligence.** Add a structured LLM provider configurable in BSH
  settings, integrate composition and delegation scoring, and enforce hard
  model constraints and redaction in decision journals.
- **MCP context.** Advertise the MCP gateway to the model and support discovery
  and retrieval of resources, URI templates and prompts.
- **Tool discovery.** Improve core tool availability and tool schema accounting
  across turns.
- **BSH navigation.** Add right-side turn previews and persistent bookmarks,
  with compact hover marks that vary across four neighboring turns per side.


## v4.1.57 (2026-12-31)

The Decision Intelligence runtime is now available from the Python and
JavaScript bindings.

- **Python (`nbos`).** `from nbos import DecisionRuntime` exposes the
  runtime with constructor/`from_config`, `enabled`, async `decide(request, mode)`,
  `journal(query, access)` and `contracts()`. Configuration uses the BSH
  `[decision]` JSON shape and the host adapter registry (deterministic, mock,
  generic HTTP, Jev, NVIDIA SystemOne/Nemotron); absent or `enabled = false`
  is a no-op.
- **JavaScript (`jsbos`).** `import { DecisionRuntime } from '@open1s/jsbos'`
  exposes the same surface (`fromConfig`, `enabled`, `decide`, `journal`,
  `contracts`), with generated TypeScript declarations.
- **Core runtime.** `DecisionRun` and journal query/access now serialize for
  binding use; the contract registry exposes its registered contracts.
- API reference and Decision Intelligence docs updated; Python and JS tests
  added.

## v4.1.56 (2026-12-31)

Decision Intelligence is now an optional, provider-neutral runtime for finite
candidate decisions, configured in BSH settings and disabled by default.

- **Decision runtime (`react::decision`).** Versioned decision contracts and a
  pluggable `DecisionProviderAdapter` registry, evaluator with validation,
  calibration/threshold profiles, abstention/escalation/fallback, a bounded
  redacted journal, and an offline benchmark runner. Core ships
  `deterministic`, `mock` and generic JSON-over-HTTP adapters; Jev and NVIDIA
  SystemOne/Nemotron (`noul`) are optional host plugins.
- **ReAct integration.** Opt-in hooks for tool ranking (shadow, or flagged
  low-risk reordering), model routing shadow, and pre-tool `action.safety`
  which can block an unsafe tool call in flagged mode without granting
  permissions or bypassing policy/approval.
- **BSH Settings > Decision.** `[decision]` in `~/.bos/bsh/settings.toml` is
  editable in the UI with dropdowns for adoption mode, provider kind and the
  vault API key entry. Absent or `enabled = false` keeps the existing LLM path
  byte-identical; enabled config errors are surfaced as diagnostics.
- **Composition boundary.** Decision ranking never bypasses
  `capability::proposal::approve` or `resolve_approved`.

See `docs/decision-intelligence.md` and `docs/rfc/decision-intelligence.md`.

## v4.1.55 (2026-12-30)

Extensions can now generate media: a capability provider declares text, image,
video or audio capability, and the host hands the result back as an artifact.
Full access reaches outside the workspace, and prompt-cache reads show up in
the context meter.

- **Capability providers (Ferris FCP).** A manifest 2.0 package may declare
  `capability-provider`; each descriptor becomes an agent tool when the
  extension is installed and granted. Generated media lands in the host
  Artifact Service - opaque ids, SHA-256 integrity, quota, per-read
  authorization, revocation and GC - so image and video bytes never pass
  through the model context. Providers can be wasm or process extensions, the
  author SDKs are `sdk/python/ferris_capability.py` and
  `sdk/typescript/ferris_capability.mjs`, and federation transfers delegated
  media as artifacts. See `docs/ferris-capability-provider.md`.
- **NVIDIA NIM example.** `examples/extensions/nvidia-nim` is a complete
  provider over the NIM media endpoints (Cosmos3 text2image and video) with a
  config schema, manifest and tests.
- **Prompt-cache accounting.** The OpenAI-compatible, Responses and Anthropic
  paths report the cached share of a prompt, so the context meter and the
  auto-compaction pressure see cache hits instead of only billed input.
- **Context meter breakdown.** The legend is fitted to the reading the provider
  billed - the system prompt and tool schemas on their own text, the transcript
  takes the remainder - so the three buckets add up to the figure the header
  prints, and the bar fills only the reading's share of the track.
- **Full access outside the workspace.** `danger-full-access` reaches the
  baseline policy as `read-full-access` and `write-full-access`; `.git` and
  `.bsh` internals stay write-protected wherever they are.

## v4.1.54 (2026-12-25)

Model-facing tool names are unified to verb-first, self-describing names across
jobs, tasks, federation, schedules, agents and mail; metadata, guidance, policy,
UI, bindings and docs follow.

- **Job tools** — `job_list` / `job_output` / `job_kill` are now `list_jobs` /
  `poll_job` / `kill_job`. There is no `spawn_job`: background jobs start with
  `bash`'s `run_in_background` flag.
- **Task tools** — `task_create` / `task_join` / `task_status` / `task_list` /
  `task_retry` / `task_graph` / `task_cancel` are now `spawn_task` / `poll_task` /
  `poll_task_status` / `list_tasks` / `spawn_task_retry` / `spawn_task_graph` /
  `kill_task`.
- **Federation tools** — `federation_status` / `federation_peers` /
  `federation_capabilities` / `federation_delegate` / `federation_await` /
  `federation_cancel` / `federation_query` / `federation_cleanup` are now
  `poll_federation_status` / `list_federation_peers` /
  `list_federation_capabilities` / `spawn_federation_delegation` /
  `poll_federation_delegation` / `kill_federation_delegation` /
  `poll_federation_peer_knowledge` / `kill_federation_peer_artifacts`.
- **Schedule tools** — `schedule_list` / `schedule_create` / `schedule_edit` /
  `schedule_delete` are now `list_schedules` / `spawn_schedule` /
  `edit_schedule` / `kill_schedule`.
- **Agent tools** — `subagent` / `interrupt_agent` / `talk_to` / `listen` are now
  `spawn_agent` / `kill_agent` / `send_agent_message` / `poll_inbox`.
- **Policy, UI and guidance follow the new names.** The baseline gated
  capability list, `CORE_TOOLS`, tool views and metadata, settings/template
  vocabulary, TUI labels, binding docs/tests and the policy/task/federation/
  scheduling docs are updated. Federation wire `task_*` operations and
  conceptual `subagent` identifiers stay unchanged.

## v4.1.53 (2026-12-25)

The model-facing prompts are tighter, and the initial tool scope comes from one
shared list instead of being repeated in two places.

- **Prompt prose is tightened without changing the rules.** The shared workflow
  contract, discovery guidance, per-tool guidance, shipped personas, harness
  context and the built-in tool descriptions and parameter docs say the same
  thing in fewer bytes.
- **One core tool scope.** `bsh::prompts::CORE_TOOLS` / `core_scope()` is the
  single list behind the initial tool array (`caps::workspace_tool_scope`):
  ask_user, bash, edit_file, glob, grep, listen, read_file, run_code, sed,
  subagent, talk_to, write_file, plus the `job_` prefix. Every other registered
  tool stays callable through `find_tool`, which returns its schema on demand.
- **Guidance follows the advertised tools.** `append_tool_guidance` appends a
  per-tool paragraph only for a tool the initial array carries, so a tool
  outside the core (codel, patch, web_search, MCP, ...) no longer spends prompt
  bytes up front.
- **Prompt budget refreshed.** `docs/bsh-prompts.md` records the new layer byte
  counts and names the core scope.

## v4.1.52 (2026-12-25)

The context meter reports the model's own context size, auto-compaction folds
on that measured pressure, and the stat row shows a live token rate only while
output is arriving.

- **The context meter reads the last model call, not the turn's sum.**
  `MessageUsage`/`TurnUsage` now carry `context_tokens` from the final model
  call of a turn, so a multi-step tool loop no longer adds every call's prompt
  to the meter (a ~198K request with nine calls read as ~1.8M / 1M = 100%
  instead of ~19%). Rows written before the field price the next request
  instead of trusting that summed figure.
- **Auto-compaction honours the provider-measured context.** The pre-turn
  trigger also compares the transcript's newest `context_tokens` against the
  same four-fifths ceiling, so a tokenizer denser than the character heuristic
  still folds at the configured pressure; the window and Host paths share it.
- **The stat row's token rate is live and honest.** It is computed from
  streamed text and reasoning deltas over a sliding window with a one-second
  floor, appears with the first delta, hides after 1.5s with no output (tool
  waits, thinking pauses, turn end), and only reports the active streaming
  session instead of mixing in an older turn's usage.
- **A pre-push hook gates formatting and lints.** `.githooks/pre-push` runs
  `cargo fmt --all -- --check` and `cargo clippy --all-targets -- -D warnings`;
  enable it with `git config core.hooksPath .githooks`.

## v4.1.51 (2026-12-24)

A model's context limit is measured instead of assumed, and a model can carry
its own auto-compact threshold.

- **Model context limits come from the provider (#531).** A new capability
  subsystem discovers per-model limits as typed evidence (`context.total_max`,
  `context.input_max`, `generation.max_output`, …) from each provider family —
  OpenAI-compatible endpoints, NVIDIA NIM, Anthropic, Ollama, HuggingFace and
  local GGUF metadata — with a cache, stale-last-known-good fallback and a
  resolver that never invents a default: an undetected limit stays unknown.
- **The model picker and editor show the detected window.** Fetching a
  provider's model list now runs through the capability service, so the picker
  lists each model's context length and a model row repaints its resolved window
  as the id or window is typed.
- **Per-model auto-compact threshold.** A model entry carries an explicit
  `context_window` and `auto_compact_threshold`, edited in the row's advanced
  options with numeric-only input. Effective context resolves explicit window →
  detected limit → workspace `context_budget`, and a zero `context_budget` still
  disables compaction.
- **One pressure ceiling for both folds.** `runtime::compaction::trigger_ceiling`
  derives the pre-turn trigger and clamps a declared threshold to what the
  window can prompt; the engine's mid-turn budget uses the same ceiling, so a
  model's threshold also fires during a turn, not only before it.

## v4.1.50 (2026-12-23)

A rebuild replaces the graph it removes, and a queued merge can no longer put
an empty shard back.

- **A queued merge pass no longer rebuilds a removed shard.** `GraphStore::save`
  hands its merge pass to a background thread, so the pass can reach the store
  after a `remove` already dropped the generations it was queued for. It opened
  the shard with `Shard::open_with`, which creates the directory, and so
  published a fresh empty shard back into the removed path. The pass now returns
  early when the shard directory is gone; the caller holds the exclusive store
  lock, so a `remove` cannot race the check.
- **The `v4.1.49` release run is green again.** Its core-workspace lane failed
  on `graph_store::tests::a_rebuild_replaces_the_generation_instead_of_layering_on_it`
  for exactly this reason, and the case is now covered by a deterministic test.

## v4.1.49 (2026-12-23)

A reply that repeats itself instead of acting is now caught as a loop.

- **Degenerate replies are a loop kind.** A model that narrates instead of
  acting — the same short lines over and over with no tool call and no answer
  in them — produced no call-level loop shape, so the reply was streamed to the
  reader and returned as the final answer. The reply body is now tested for its
  own shape (`degenerate_repeats`, a `LoopKind::Degenerate` signal) and the
  recovery machine nudges the model to state the answer once, then redirects,
  then terminates.
- **The flood is cut off while it streams.** Streamed text is checked as it
  arrives, so the degenerate reply stops mid-stream instead of streaming to the
  output cap, and neither the thought nor the session nor the answer ever
  carries it.
- **A terminated run stays terminated.** `RunSafety::complete` no longer
  overwrites a run that already ended by budget, cancellation, failure or loop.

## v4.1.48 (2026-12-23)

No agent run can execute indefinitely any more, and Enter answers the keystroke.

- **Every run has a finite budget.** A ReAct run accounts each model turn and
  each tool call against an `ExecutionBudget` — model turns, tool calls, wall
  time and recovery attempts — and checks cancellation and a wall-clock
  deadline before every step, so a run ends with a stated
  `TerminationReason` instead of continuing forever.
- **Loops are detected without another model.** A deterministic detector
  fingerprints responses, tool calls, results and call/result exchanges and
  reports repeated responses, repeated calls, repeated exchanges, oscillation,
  stagnation and delegation cycles.
- **Recovery is bounded and corrective.** The first signal nudges the model to
  stop repeating itself, the next blocks the repeating call and redirects it to
  a different tool or to plain text, and the last terminates the run. Blocked
  calls are skipped and reported rather than executed, and the guidance reaches
  the model as host guidance on the next turn.
- **Tool invocations are correlated.** Each call is tracked by its id from
  decision to result, and a run's phases, counts, loop signals, recoveries and
  termination reason are exposed as `RunDiagnostics` on the engine and the
  run's diagnostics slot.
- **Enter paints your message at once.** The submission now draws the reader's
  own row before the turn behind it is built, so a send no longer waits for
  skill, tool-schema and extension-manifest assembly (~90ms) to finish.

## v4.1.47 (2026-12-19)

The Audit, Run trajectory and Review views now follow the font size setting like the rest of the interface.

- **Audit, trajectory and review scale with the content font size.** Their
  text, line heights, row heights and fixed column widths were written at
  fixed pixel sizes and ignored Settings → General → Font size. Every string
  and the layout around it now derives from the same content-size delta as the
  transcript, so raising or lowering the size grows or shrinks these views
  without clipping labels or misplacing rows.
- **Virtualized lists and scroll geometry stay exact.** Change rows in Review
  and rows in Run trajectory recompute their height from the current delta,
  and the trajectory scroll band follows the same height, so rows stay aligned
  at every size.

## v4.1.46 (2026-12-19)

The built-in themes now guarantee readable contrast, and fonts can be sized and chosen.

- **Every built-in theme meets 6:1 text contrast.** BSH Light, BSH Dark,
  Moonlight II, Tomorrow Night Blue and the two Visual Studio themes were
  retuned so text, muted, faint and status colours reach at least 6:1 against
  every surface they sit on — page, sidebar, selected row, fills, hover and user
  bubble. `faint` no longer washes out (`muted` is blended at 0.10 instead of
  0.30), syntax and diagnostic colours were repaired, and borders gain a clearer
  hierarchy. Tests pin the 6:1 floor for the BSH and built-in extension
  palettes.
- **Solid controls choose their own ink.** Buttons, badges, menu selection and
  pressed states derive their foreground from the background contrast instead
  of hard-coded white, so an extended or retuned palette cannot leave an
  unreadable label.
- **Configurable interface and code fonts.** Settings → Appearance adds
  Interface font and Code font fields, stored as `general.ui_font_family` and
  `general.code_font_family`. An empty field keeps the platform default; a
  family not installed on the machine is refused with a hint instead of being
  passed to the renderer.
- **Larger default type.** The default content size rises from 14px to 16px;
  body and sidebar text rise to 15px and chips to 13px. Code blocks and tool
  step output now scale with the content size instead of staying at a fixed
  11px.

## v4.1.45 (2026-12-19)

VS Code extension commands stay in the interface: they are no longer registered as agent tools.

- **Contributed commands are UI commands, not agent tools.** `contributes.commands`
  from a VS Code extension appear in the BSH command palette and can be addressed
  by UI actions through their folded contribution id, but `Runtime::tools` no
  longer exports them. A package that only contributes commands therefore adds no
  tool schema to the model's context, and the agent cannot invoke a UI command
  through `call_tool`; `call_tool` returns not-found for it.
- **No tool descriptors from the VS Code runtime.** The Ferris factory now
  publishes an empty tool list for VS Code packages, matching the runtime, so
  activation no longer exposes contributed commands to the agent's tool registry.
- **Tests updated.** The VS Code e2e and unit tests assert that a package installs
  and activates while its contributed commands stay out of the agent tool set.

## v4.1.44 (2026-12-19)

Pressing Enter now reaches the model immediately: the hidden intent-classification round trip that preceded every turn is gone, so the waiting cursor only reflects the real answer.

- **No hidden model call before a turn.** The desktop runner and the host
  runtime used to classify the prompt with the model whenever the local
  classifier answered `Unknown` and the input was at least twelve characters —
  which almost any ordinary Chinese question is. That extra request carried the
  full agent system prompt, could stall for up to eight seconds with retries,
  and held the interface in its waiting state before the answer had even
  started. Both call sites now use the local, deterministic
  `intent::classify` directly.

## v4.1.43 (2026-12-18)

The BSH GUI ships a theme set: four VS Code palettes are compiled into the app
beside the BSH light and dark themes, and an extension theme now reaches every
surface the kit draws, not only the views' own tokens.

- **Built-in VS Code themes.** Moonlight II (`atomiks.moonlight`), Tomorrow
  Night Blue (`vscode.theme-tomorrow-night-blue`) and the two VS Code defaults,
  Dark (Visual Studio) and Light (Visual Studio), ship with the app. Each is an
  extension theme reduced to the host palette tokens and listed beside
  extension-contributed themes, under the marketplace extension id its card
  names, so they are selectable in Settings → Appearance without installing a
  package.
- **An extension theme is applied to the kit, not only to the views.** The
  palette is layered onto the kit theme config with every colour token replaced
  by the extension's own, so diffs, inputs, popovers and code blocks follow the
  theme. A white code block behind a dark theme was the kit staying on its own
  light palette.
- **Solid fills choose their own ink.** Emphasis controls (primary button,
  chosen segment, badge) take a fill and an ink picked by WCAG contrast ratio
  instead of an inverted text colour, so a light theme no longer paints a white
  chip on a white page and the dark theme's pastel accent no longer washes out
  its label.
- **Light-theme legibility.** The composer, sidebar, right panel, review pane,
  memory pane, federation pane, slash palette, transcript and settings rows read
  their ink and fills from the active theme rather than fixed white.
- **Contributed commands as agent tools.** A VS Code extension's
  `contributes.commands` are offered to the agent as tool descriptors under a
  folded contribution id, and the folded id maps back to the declared command
  when the agent invokes it.
- **Legacy 1.0 panels may name their own tool.** A 1.0 panel document declares
  no binding table, so its controls name an in-package contribution: the action
  is validated with the manifest's contribution-id grammar (bare or dotted) and
  the binding-table check stays for 1.1 documents.
- **Windows webview resources.** The webview resource handler reads the
  file-URI form a Windows request arrives in (`/C:/Users/...`), dropping the
  leading slash before the drive and accepting only a disk prefix, so webview
  resources load instead of answering 404 and 403.

## v4.1.42 (2026-12-18)

VS Code extensions run inside BSH. The Ferris extension framework now hosts
VS Code extensions on a Bun-based extension host, the marketplace searches and
installs VSIX packages, and the contribution publication root is atomic and
generation-scoped.

- **VS Code extension host.** A Bun-based extension host starts, connects back
  over a Unix socket, and speaks the upstream `PersistentProtocol` handshake and
  RPC messages. VS Code extensions are activated through
  `ExtHostExtensionService.$activate` and their contributed commands are invoked
  through `ExtHostCommands.$executeContributedCommand`. The host implements the
  `vscode.workspace`, `vscode.window`, `vscode.commands`, `vscode.secrets`,
  `vscode.tasks`, `vscode.debug` and `vscode.extensions` API surfaces, mapped to
  BSH's own workspace, terminal, vault and task subsystems.
- **VS Code marketplace.** The extension manager's Market tab searches the VS
  Code gallery and installs VSIX packages beside native Ferris extensions. The
  gallery client queries the `extensionquery` API, resolves the VSIX asset, and
  hands the archive to the Ferris package store for installation and trust
  evaluation.
- **Webview rendering.** Extension webviews render through a local HTTP surface
  that rewrites `asWebviewUri` resources, injects the `acquireVsCodeApi()`
  bridge script, relays `postMessage` in both directions, and keeps one SSE
  stream per open page for extension-to-webview messages.
- **Atomic contribution publication.** The Ferris contribution publication root
  is now one immutable revision: commands, panels, tools and other contributions
  publish as a single snapshot that both the Agent runtime and the BSH host
  consume. A half-activated extension never leaves the UI in an inconsistent
  state. The publication root is generation-scoped, so a Ferris extension's
  contributions are visible only within their activation generation.
- **Generation-scoped contribution visibility.** The Agent runtime preserves
  contribution projections across clones and pins them across logical turns, so
  a tool discovered in one turn remains callable in the next without re-discovery.
- **Strict immutable skill staging.** The skill loader stages skills as immutable
  candidates with strict input validation, so a skill that fails validation never
  reaches the agent's context.
- **CI release gate.** The BSH release gate now runs Ferris extension and GUI
  panel tests, so a release cannot ship with a broken extension host or panel
  surface.
- **TypeScript SDK contract.** The Ferris TypeScript extension SDK authoring
  contract is defined, giving extension authors a typed API surface for building
  Ferris extensions in TypeScript.

## v4.1.41 (2026-12-13)

The two stops stopped sharing one button, and each stop now reaches the agent the
reader is actually looking at.

- **The composer's stop is a group.** The round control keeps the common job -
  stop the turn on screen, else send - and the caret beside it opens the menu
  that names both rows: Stop turn and Stop session. One click still does the
  likely thing; the session stop is one more click away instead of a trip to the
  session list. The fill sits on the group, so both halves are one pill, and the
  caret stays while the session still runs agents after its turn settled - a
  settled turn can leave children running, and then the round control has
  nothing to end while the session stop still has work.
- **Stop turn ends the child on screen.** Selecting a child agent no longer
  withdraws the primary stop: that child is the turn on screen, so the same
  round control interrupts it and leaves the parent turn behind it alone. A
  session row is not a turn, so stopping a session still goes through the
  session stop rather than the round control.
- **`/cancel` reaches the agents a settled turn left running.** With no live
  turn, `/cancel` used to refuse and point at `/stop`; now it names those
  children, asks for the same confirmation, and stops them, because they are
  the turn's own work. `/stop` remains the whole-session stop.

## v4.1.40 (2026-12-12)

The tagged tree passes the gate again. Rust 1.98 tightened three lints that
v4.1.37 through v4.1.39 left behind, and each one fails a pipeline under
`-D warnings`, so this release carries the clean tree and nothing else.

- **The gate v4.1.37 left failing is clear.** The nested `if`s clippy flags
  collapsed across `bus`, `agent`, `ferris-core` and `bsh`; the single-input
  lifetimes are elided and the useless `format!` is gone from `react`; the
  needless borrows and the `len` without `is_empty` are gone from `codel-mcp`;
  the let-and-return is gone from the composer column; and the mailbox,
  subagent and parser hunks rustfmt had left behind are formatted.
- **The url scope guard is one let-chain.** The nested `if` there is
  `collapsible_if` under `-D warnings`, which failed the windows extensions and
  rust workspace gates on v4.1.39; it now reads as a single `if let ... && ...`.
- **Scan plans score by slot, not by index.** Three range loops in the scan
  plans were `needless_range_loop`; they now walk `iter_mut().enumerate()` the
  way the `FtsSearch` arm already did.

## v4.1.39 (2026-12-12)

Two things an agent could not do became ordinary: write to another agent and
read the answer when it wants it, and tune the model its workspace runs on from
a file in the workspace itself.

- **Every agent has an address, and mail is one call.** `talk_to` writes to a
  parent, a sibling or a child (`to`), quoting the id it answers
  (`in_reply_to`), and `listen` prints the agent's own address and the roster
  it may reach before draining the inbox. `talk_to` defaults to
  `wait_seconds` 0: it delivers, returns the receipt and leaves the answer for a
  later read, so a sender that does not need the reply never blocks. Passing
  `wait_seconds` (up to 300) waits for the answer and returns it as `reply`.
- **Mail travels on the bus, so an address reaches another process.** An
  envelope is published on `bos/agent/mail`, the mailbox holding the address
  writes it into the recipient's inbox, and that mailbox confirms the write on
  `bos/agent/mail/ack`. `deliver` returns only on the confirmation, so a message
  written by another process is a delivery and one no mailbox wrote is an error
  rather than a claim of delivery. The session is one loopback endpoint with
  scouting off, so agent mail is never announced on the LAN, and `BOS_MAIL_PORT`
  keeps two installations on one machine apart. `peer:<name>` addresses an
  enrolled federated peer, whose answer is a task read with `federation_await`.
- **The answer path travels with the message.** Each copy carries `reply_to` and
  `how_to_reply` - the ready-to-call `talk_to` that answers it, quoting the id
  - so an agent rebuilt from its own transcript replies without being told the
  protocol first. A reply is matched by `in_reply_to` and falls back to the
  oldest message from that sender, so a recipient that forgets to quote still
  answers instead of hanging the sender. Waiting is a subscription, not a poll:
  one signal per address and one per settled run, so an answer is read the
  moment it exists and a quiet recipient costs nothing until the deadline.
- **Subagents answer through mail.** A child's final message lands in the
  starter's inbox when the run settles - success or failure - and the child's
  prompt names the parent that started it and `talk_to` as the way back, so
  the parent reads the answer with `listen`. `subagent_result` is gone and
  the delegation guidance ends with the same instructions. A standing system
  prompt says when writing is worth a turn and when the turn's own read, grep or
  run is not, and it is keyed on the mail tools rather than on `subagent`, so an
  agent that can only read its inbox still carries it.
- **`MODEL.md` tunes the model a workspace runs on.** Frontmatter in the
  workspace root sets `temperature`, `max_tokens`, `reasoning_effort` and
  `api_mode` over the settings files for every turn in that workspace, and the
  vocabulary is sampling only: a file that names `model`, `base_url` or
  `api_key` is refused with that reason, so switching models never invalidates
  it. The body is prose the model reads per turn the way it reads `AGENTS.md`.
  The ladder is built-in defaults, the settings files, `MODEL.md`, then a skill
  the turn invokes - a `SKILL.md` `model:` block written in the same four keys,
  applied to the turn that invokes the skill. A value no request may carry is
  refused rather than clamped, and the layer below stays in force with the
  reason logged.
- **The tune arrives commented out, and reaches the bindings.** The desktop app
  writes the template when it opens a workspace and a host that names a root
  seeds it on its first read; every field is commented, so the vocabulary
  arrives without changing behaviour, and an existing file is never overwritten.
  The JavaScript binding names the root with `workspaceRoot` and the Python
  binding with `workspace_root` / `with_workspace_root`, both handled where the
  agent is built, so an upper layer passes it through and a run that names no
  root reads no `MODEL.md`.
- **The comment sweep the policy asked for landed.** The narration the v4.1.38
  rule retired is gone from the workspace - roughly 47,000 lines across 606
  files - leaving the intent, invariant and safety comments that carry
  information code cannot.

## v4.1.38 (2026-12-12)

Comments became a stated rule instead of a habit: the contracts BSH ships now
ask for self-explanatory code, and review looks at the comments a change adds
rather than the code alone.

- **The contracts ask for self-explanatory code.** The framework's workflow
  guidance, the BSH coding contract and the complete-persona footer say to
  comment only non-obvious intent, invariants, constraints, algorithm rationale
  and safety contracts - never narration, restated names or decorative
  boilerplate - and to keep required API docs and accurate `// SAFETY:`
  explanations. The framework clause is worded to fit the 6,000-byte budget the
  static prompt carries on every step, and carries no tool name and no backticks
  so a host that names its own tools still reads true.
- **Review checks the comments too.** The review route inspects changed comments
  for narration, redundancy, stale claims and contradictions, and reports one
  only when it materially harms clarity or correctness, preserving intent,
  invariant, API and safety documentation. Style preference is not a finding and
  unrelated comment cleanup is out of scope.
- **`AGENTS.md` carries the policy.** A new section states the rule for
  narration, boilerplate, intent, algorithms, safety contracts, public APIs,
  truthful comments and comment-count targets, and says to prefer better names,
  types and boundaries over comments that compensate for unclear code.
  `docs/bsh-prompts.md` records the two new decisions with the clause each one
  ships, quoted verbatim like every other row.

## v4.1.37 (2026-12-11)

A machine that installed BSH still had no `bsh` to type, and the one file it
was told to edit was a `host.toml` it did not have. The account menu now
installs the command, and `bsh config` writes both configuration files as
commented templates where the window, `bsh tui` and `bsh host` read them.

- **`Install CLI command` is in the account menu.** On macOS and Linux it links
  the running executable into `/opt/homebrew/bin`, `/usr/local/bin` or
  `~/.local/bin`, whichever is writable, and the notice names the directory and
  says whether a shell already searches it. Windows copies nothing: the command
  is `bsh.exe` in the folder the app already runs from, so the install adds that
  folder to the user `PATH` under `HKCU\Environment` and broadcasts
  `WM_SETTINGCHANGE` - no administrator and no Environment Variables dialog. A
  terminal already open keeps the `PATH` it started with, which is what the
  notice tells the reader.
- **`bsh config` writes both configuration templates.** A commented
  `settings.toml` in the bsh home - the file the window, `bsh tui` and `bsh host`
  resolve the model out of first - and a commented `host.toml` in the runtime
  data directory, whose `[agent]` is the fallback for a machine whose
  `settings.toml` names no model. Every value a template shows is the built-in
  default, so writing one changes nothing until a line is filled in; an existing
  file is never replaced without `--force`, and `--print` shows both without
  touching disk. The command is answered before any window exists, so it works
  on a machine with no display.
- **The "no model configured" refusal names a file that exists.** It names
  `settings.toml`, the `host.toml` path the Host actually reads and
  `bsh config`, instead of pointing a fresh machine at one file it does not
  have.

## v4.1.36 (2026-12-10)

A request now carries less of what it already has: a tool definition the
conversation stopped using leaves the array, a repeated tool result folds into
its newest copy, an idle skill body becomes one line naming the skill, and a host
context block is injected once instead of once per turn. A policy can shape the
sampling parameters a turn is about to send, behind a per-workspace setting that
is off by default, and an MCP stdio server can be started with the environment it
needs.

- **A definition discovery ages on a clock as well as on idleness.** A schema
  `find_tool` revealed and the model never called had no call to count idle turns
  from, so it rode every step of the turn and every later turn of the
  conversation. It now expires after 300 s, leaves the live context and returns
  its bytes to the turn's budget; the array the host admitted is never recorded,
  so `read_file`, `bash` and the rest of the core surface cannot age out, and a
  definition the model did call is settled for the rest of the turn.
- **A definition the conversation stopped using leaves the array.** The array is
  rebuilt from the registry every turn, so nothing remembered that the model had
  not touched a tool for twenty turns. Over the same `mid_turn_ceiling` the
  mid-turn compaction uses, a name `find_tool` handed over and the conversation
  has since left behind is withheld (`WithheldReason::Aged`), stays registered,
  stays callable by name, is priced into the admission and comes back when it is
  called again. A request that fits keeps every definition.
- **A repeated tool result folds into its newest copy.** Reading the same file
  twice, re-running a command or listing a directory again re-sent the older
  bodies for the rest of the conversation. The newest byte-identical body is kept
  verbatim and each older one becomes a one-line stub naming the tool and the
  turn that holds it - a body only, never a message, so every `tool_call_id`
  stays paired and in order. The pass is deterministic, idempotent and runs on
  every step, because a duplicate costs bytes whether or not the request is long.
- **An idle skill body becomes one line naming its skill.** A `/name` gesture or
  a `load_skill` attaches the whole instruction block, and it stayed in the
  history for the rest of the conversation - usually the largest single block it
  carried. After 8 user turns without a use, the block keeps its framing and its
  place and its interior names the skill and the `load_skill` call that restores
  it. Armed only over the ceiling, because there the choice is between that
  reference and a compaction that drops whole turns.
- **Host context blocks are deduplicated where they are placed.** A batch
  carrying two byte-identical blocks used to place both, and nothing downstream
  could merge them: a context row is neither a tool result nor a skill block. The
  inject paths now also compare a block against what they just pushed, and each
  per-turn slot keeps one row, so a long live session carries one runtime
  snapshot, one time-context and one instructions row rather than one per turn.
- **One name rides a request once, and it executes the definition the request
  advertised.** A registry tool that owned a hosted name (`web_search`, the skill
  search) produced two entries for one name, because the hosted entries were
  appended after admission deduplicated; a package tool that shadowed a built-in
  was advertised under the built-in's schema but executed the package's tool,
  because two registries disagreed about who owns a name. Both now resolve to the
  build registry's definition on every surface - advertised, validated and
  executed.
- **`capability_tool_names` enumerates names instead of materializing every
  definition.** It sat on the request path and only ever needed names, yet it
  projected them out of `all_tools`, so a request generated the schema of every
  withheld tool to answer with a name it already held: 0.366 → 0.017 ms in debug
  (21×) and 0.036 → 0.002 ms in release (18×) over a 48-tool catalogue. Nothing
  is sent differently; the saving is internal CPU and allocation.
- **An MCP stdio server can be given an `env` map.** The variables a server
  expects from its environment - a proxy, a region, a token - no longer need a
  wrapper script or a shell: the pane edits them one `Name=value` per line, the
  leading `Name=value` words of a pasted launch line are lifted into it, and the
  saved file writes `env` inside the block that owns it. A name that is not a
  variable name, or a value spanning lines, refuses the save instead of starting a
  child without the setting the reader believed it had. A changed environment
  reconnects the server.
- **A generation-policy round can shape a request, and it is off by default**
  ([#466](https://github.com/open1s/bos/issues/466)). `generation_policy` is one
  workspace key - `off`, `observe` or `adaptive` - read at build time; a value
  that names no mode is refused and stays off, because a typo must never enable a
  mode that rewrites a request. `Adaptive` samples advice from a policy
  (temperature, reasoning effort), runs it through a bounded coordinator and a
  validator, and writes back only a value that passed - a policy that panics,
  runs past its 5 ms budget, or advises a locked, unknown-capability,
  unsupported or out-of-range value changes nothing. A temperature or reasoning
  effort the reader configured is `UserExplicit`, so an acting round may not
  overwrite it, and a decision record joins the send by `request_id` without ever
  carrying prompt text or a credential. `Observe` records the same decision and
  sends the request unchanged.
- **Settings > Agent loop > Generation policy round** is a three-way select over
  the same key, not a switch - `observe` is a real mode with no switch word - and
  `/set generation-policy <mode>` writes it through the same parser. The stored
  value is always the canonical mode name.

Evidence: the lifecycle audit and its measurements are `docs/tool-schema-lifecycle.md`
(§3), and the two ageing passes are pinned by
`react::llm::ageing::tests::an_older_duplicate_is_folded_and_the_newest_is_kept`,
`…::an_idle_skill_body_is_aged_out` and
`react::engine::ageing_tests::an_uncalled_discovery_ages_out_of_the_request`;
admission by `agent::agentic::tests::an_idle_definition_leaves_a_pressed_request`
and `…::a_core_definition_is_never_aged`; the name ties by
`…::a_hosted_tool_never_doubles_a_registered_name` and
`…::a_live_tool_does_not_take_over_a_built_in_name`; the inject paths by
`caps::tests::one_turn_never_injects_the_same_block_twice`. The generation round
is recorded in `docs/rfc/generation-policy.md` and pinned end to end by
`caps::tests::the_workspace_setting_chooses_the_generation_policy_mode`,
`settings::edit::tests::the_generation_policy_takes_its_three_modes_and_the_switch_words`,
`ui::shell_tests::the_generation_policy_row_writes_the_mode_the_builder_reads`
and `agent::generation::apply::tests::the_decision_carries_the_request_id_it_shaped`.

## v4.1.35 (2026-12-09)

A `run_code` program whose completion value was larger than one socket buffer
now receives the whole frame instead of a cut JSON document.

- **The broker serves each accepted connection at the blocking pace the write
  expects.** macOS and the BSDs hand back an accepted stream that inherits the
  listener's nonblocking flag, so a helper result past one buffer was written in
  part and the program decoded a truncated frame. The broker clears that flag
  and sets a five-second write timeout, so a program that never reads its side
  cannot wedge the broker thread.

Evidence `caps::tests::a_helper_result_past_one_socket_buffer_arrives_whole`
reads a 40 KB file through a `run_code` program and asserts the byte count comes
back whole.

## v4.1.34 (2026-12-09)

codel's index sits on the storage engine and the query layer cloned from xerj,
and the index a workspace keeps is cheap to update again: a save asks the shard
only what moved since the last one, and the merge pass runs after the save has
returned instead of inside it.

- **The store is a shard of segments.** Documents land in segments that carry
  their own doc values, term index and stored columns; each append is made
  durable by the write-ahead log, and the stored columns decode through one
  codec that hydrates the rows a query named instead of the whole section.
- **A save starts from its watermark.** The manifest records the sequence the
  last generation published, so a save walks only the documents whose newest
  copy sits above it and skips a segment whose rows all sit at or below it,
  instead of decoding every segment's stored column to rebuild the fingerprints
  the save already knows.
- **The merge pass leaves the save.** Compaction folds the small segments the
  appends accumulate. It now takes the store lock the save released, so nothing
  a save publishes waits behind it, and a load that meets a side-car naming the
  older generation decodes the manifest out of the segment rather than failing.
  `graph_store::set_background_merges(false)` keeps a caller that inspects the
  directory - a benchmark, a test asserting the segment layout - on the
  foreground pass.
- **The query layer parses, plans and executes.** The `xerj` query DSL arrives
  with its parser and analyzer registry, a planner over shard doc values and term
  index, and a shard-level executor, so a request names terms, phrases, ranges,
  prefixes and wildcards against the same documents the graph is stored in.

Evidence `crates/codel/tests/xerj_clone.rs` holds the upstream analyzer, BM25
and normalizer expectations; `crates/codel/tests/query_shard_exec.rs` executes a
parsed request against a real shard;
`shard::tests::the_watermarked_walk_answers_only_what_moved_after_it` and
`graph_store::tests::a_full_save_keeps_the_copies_it_holds_and_drops_a_stray_document`
pin the watermarked walk and the save that extends a generation.
`crates/codel/benches/pipeline.rs` measures the stages against
`benches/baseline.json`, and `crates/codel/examples/store_probe.rs` prints the
same numbers for one workspace.

## v4.1.33 (2026-12-07)

The 4.1.32 release did not ship. Its tagged tree failed `cargo fmt --check` on
one import order, and a test of the bin depended on the order the filesystem
lists its files in. Both are fixed here; this release carries everything 4.1.32
described.

- **A delete that shares a second with another keeps one order.** Deleting a
  workspace parks its chats and then the workspace itself, so the bin holds
  several envelopes under one timestamp, and the newest-first sort left the tie
  to `read_dir` - the rows swapped places between draws. The envelope name
  breaks the tie now, which puts the workspace row above the chats it parked.

Evidence `trash::tests::same_second_deletes_keep_one_order` parks a chat and a
workspace under one stamp and asserts both the order and that it survives the
draw, and `ui::shell_tests::purging_a_workspace_removes_its_bsh_state` asks the
bin for the workspace envelope instead of trusting the row at the top.

## v4.1.32 (2026-12-07)

A session belongs to the folder that created it, and `bsh acp` now says so.
Opening the editor in another project used to answer `session/load` for a thread
created elsewhere with a failure: the connection's Host serves the folder the
editor opened, and that Host had never heard of the session. The load is
answered by the Host of the folder that does hold it - reached on the way,
attached to when one already serves it and started when none does - so the
conversations an editor had in project `a` open again after it is reopened in
project `b`.

- **The folder the editor named is the workspace.** `bsh acp` no longer walks
  up to a project root: started on `<project>/target/debug` it serves exactly
  that directory, so the file a turn writes lands in the tree the editor shows
  instead of a parent the reader never opened. `bsh tui` still walks up,
  because a shell can begin in any subdirectory of a checkout.
- **A data directory records the folder it serves.** `workspace.json` beside
  the Host's state is rewritten on every start, so the machine can find the
  folder that holds a session document while that folder's Host is not running.
  One small file per data directory, rewritten rather than accumulated.

A message's clock is milliseconds. Rows were stamped in seconds while every
reader divides by a thousand, so a turn recorded now printed as 1970 in the
transcript, the audit view and the session list, and the gap between a turn's
start and its first output read as an offset from the epoch.

- **The unit is read, not assumed.** An instant past a trillion is already
  milliseconds, so rows the earlier runtime wrote in seconds upgrade on read and
  old sessions keep their real dates.
- **An absent instant reads as empty.** A record that carries no time draws no
  stamp instead of 1970-01-01.

The folders BSH owns inside a workspace stay out of `git status`, and the state
they hold is cleaned while the machine runs.

- **Each folder carries its own `.gitignore`.** `.bsh`, `.bsh-run` and
  `.bsh-spill` get one the moment bsh creates them, holding `*`: it covers
  itself, it covers a workspace that sits below the top of its repository, and a
  `.gitignore` the reader wrote is never rewritten. `run_code`'s scratch root
  and the spill folder no longer leave an untracked directory to commit.
- **The review store sweeps its orphans.** A turn's captured images and
  manifests only ever accumulated, and a turn that died mid-write left its
  half-written files behind. A mark and sweep now runs from the first turn of a
  process and then at most once per five minutes.
- **Lock files no longer outlive what they guarded.** Deleting a chat left
  `<id>.lock` beside the directory it protected, one per deleted chat; removing
  a history removes the lock, and a launch sweeps the orphans a killed process
  left behind.

## v4.1.31 (2026-12-06)

`bsh acp` gives each folder its own Host. One Host serves one workspace, and the
lock, journal and endpoint record under a data directory belong to that one
Host - so a data directory every folder shared belonged to whichever editor
started first: the second editor attached to it, adopted its workspace, and had
every `session/new` refused with `unsupported_cwd`. The agent now keeps its
durable state per workspace, under
`<bsh data dir>/runtime/workspaces/<folder>-<digest>`, so two editors on two
projects run side by side while two editors on one project still attach to one
Host and read one history.

- **The workspace chooses the state directory.** `bsh acp` derives it from the
  folder it serves: the folder's name, qualified by the first eight hex digits
  of SHA-256 over its canonical path - a digest that separates `work/api` from
  `play/api` and, being a plain hash of the path, never moves when the toolchain
  changes. The same folder always maps to the same directory, so a restart joins
  the Host it left behind instead of starting a second one.
- **`--data-dir` is an instruction, not a default.** A launch that names no
  directory lets the workspace choose; naming `runtime`, the state directory
  `bsh host` and `bsh tui` serve, is how a client joins the Host they run. The
  configuration still comes from that shared root's `host.toml`:
  `RuntimeConfig::relocate` moves the journal, the audit log, the lock and the
  endpoint record, and the socket only when it was the default one, so the
  settings the reader edited keep applying to every folder.

`bsh acp` also marks `ask_user` calls. ACP has no question kind, so the call
stays an ordinary `other`-kind tool call with its standard members unchanged,
and the questions ride under the protocol's reserved `_meta` key `bsh.askUser`:
`title` is the first question on one line, and `answers: "next_prompt"` is the
whole answer contract - what the reader picks arrives as the next
`session/prompt` for that session. A client that reads the marker draws the
options as buttons; one that does not reads exactly the call it read before.
Nothing changes in the Host, the window or the terminal.

`bsh host` now talks to its clients through a file instead of a socket. A
connection is a memory-mapped queue in the Host's private `ipc/` directory - a
header and two lock-free byte rings - so a connection costs the Host no file
descriptor, `max_connections` is bounded by configuration rather than by the
descriptor table, and a response is a copy and a store instead of a syscall per
frame. The frames did not change: one newline-terminated JSON value, the same
Application Contract, so every client and the terminal speak to the same Host
they spoke to before.

- **One file per connection.** `client-<pid>-<n>.queue` is the credential, the
  way the socket's inode was: the directory is 0700, the queue 0600, and the
  Host refuses a file whose owner is not its own user before it maps a byte.
  Disconnection is a flag in the header, not a broken pipe that has to be
  delivered to somebody.
- **`mmap-io` maps it on every platform.** One API for Unix and Windows, with
  atomic views, so the module names no OS and carries no `unsafe` of its own.
  A file's existence is not the connection: Unix can unlink a mapped queue and
  Windows cannot, so removal is best effort on both and the header's close flag
  ends the connection.
- **Nothing is left behind.** A queue is half a megabyte, and a create killed
  mid-way leaves a temp file as large again. The Host empties its `ipc/`
  directory on start - the instance lock proves every file there is garbage -
  removes a queue it cannot attach instead of re-reading it on every scan, and
  sweeps the directory once its last connection task ends.

## v4.1.30 (2026-12-06)

`bsh acp` can start a session again. The agent used to serve the workspace the
desktop window last had open instead of the folder the editor opened, so the
`cwd` an editor sends with `session/new` never matched the folder the agent
claimed to serve: every session was refused with `unsupported_cwd` and no turn
could start. The agent now serves the folder it was started in, and when it
attaches to a Host another BSH surface already runs it serves *that* Host's
folder - the folder its turns really run in.

- **`bsh acp` resolves its folder like `bsh tui` does.** One rule
  (`launched_workspace`, renamed from `terminal_workspace`) answers both: an
  explicit `--workspace`, else the directory the process was launched in, else
  the shell's settings. An editor starts an agent inside the project it has
  open, so no argument is needed; the Zed snippet in `docs/acp.md` is now
  `"args": ["acp"]`.
- **The Host names the folder it serves.** `QueryPayload::Catalogue` now fills
  `CatalogueView.workspace_root` from `config.canonical_workspace()` - the field
  was documented as the way a client learns the served folder and nothing ever
  populated it, so an agent that attached to a Host it did not start had no way
  to learn it.
- **The agent adopts the Host's answer.** A `session/new` cwd is now checked
  against the folder the turns really run in rather than the folder this launch
  asked for, and a refusal logs both folders, so the case "another surface
  serves a different project" says so instead of looking like a bad `cwd`. The
  boundary is unchanged: a cwd outside the Host's workspace is still refused.

Evidence: `acp::server::tests::the_host_folder_is_the_folder_served` and
`a_session_opens_in_the_folder_the_host_serves`, which launch an agent from a
folder that is not the Host's and assert that a session opens for the Host's
workspace while the launch folder keeps its `unsupported_cwd` refusal;
`runtime::cli::tests::the_terminal_serves_the_folder_it_was_started_in`. Ran
`cargo test -p bsh --lib acp::` (101 passed) and `cargo test -p bsh --lib
runtime::cli` (11 passed).

## v4.1.29 (2026-12-06)

Deleting a workspace now deletes the chats that lived in it. It used to drop
only the registry row and REHOME every chat of that workspace onto whichever
workspace became active, so a delete looked clean while the history reappeared
under a neighbour the reader never put it there - the chats escaped instead of
being deleted. They leave with the workspace now, as one undoable act per item:
each chat is parked in the bin as its own envelope, and the workspace record is
parked only after every one of them, with a failed step putting the moved pages
back.

- **A workspace delete stops its chats first.** `prepare_delete_workspace`
  stops every turn of the workspace before its files move, so a live turn cannot
  write a document back into the directory the delete is emptying. The rows are
  then dropped through the same `stop_session_turns`/`forget_session` path a chat
  delete uses, and the selection moves to a chat that remains when the one on
  screen just left.
- **The bin restores a chat, a workspace, or both.**
  `trash::park_workspace_with_sessions` parks each chat as its own envelope -
  transcript pages moved beside it - and the workspace record afterwards.
  Restoring the workspace puts the chats back into the workspace they came from
  rather than into the survivor, and a single chat can come back on its own.
  A park that fails halfway rolls back: the moved logs are renamed back and the
  envelopes already written are dropped, so a refused delete leaves the tree as
  it was.
- **Purging a parked chat frees its disk.** The park *moves* the transcript
  pages next to the envelope, so `purge_entry` now removes the log directory in
  the bin. It used to unlink only `workspace/history/<id>`, which left every
  permanently deleted chat's transcript and trajectory sitting in the bin for
  good.
- **`rehome_orphans` remains only as a net** for rows an older build left
  behind, or a row the park could not take; a delete from this build does not
  depend on it.

Evidence: `deleting_a_workspace_deletes_its_chats` (row gone, document off the
workspace root, pages in the bin, restore puts both back into the original
workspace instead of the survivor), `a_workspace_park_takes_its_chats`,
`a_parked_chat_can_be_deleted_for_good` (the parked copy is gone too), and
`deleting_a_workspace_is_parked_asynchronously`, which now deletes the workspace
the chat actually names - it had been deleting `workspaces[0]` and therefore
exercising a different workspace, so its "no chat escapes" assert could never
fail.

## v4.1.28 (2026-12-06)

This release puts BSH behind the Agent Client Protocol, in both directions. An
editor that hosts ACP agents - Zed today, and any other client that starts an
agent as a child process over stdio - can now drive the BSH Host, and BSH can
launch and drive one external ACP agent. The adapter is not a second runtime:
every method it answers is a command to the Host the window and `bsh tui`
already use, and every update it sends is a fact that Host journalled, so an
editor turn and a desktop turn are one session with one history, one goal state
and one approval record. What the editor sends with the turn arrives with it -
`@`-files, selections and terminal references travel as embedded context, and a
picture becomes the Host's own attachment - and the Host's automatic context
(vendor-neutral runtime snapshot, `AGENTS.md`, the plan, memory recall and the
time context) rides every ACP turn, because an ACP turn *is* a Host turn.

- **`bsh acp` serves the Host as an ACP v1 agent.** `initialize` advertises only
  what is dispatched, because a capability is its presence in that answer.
  `session/new` opens a Host session whose ACP id *is* the Host's id, and
  `session/load`, `session/resume`, `session/list`, `session/delete` and
  `session/close` operate on the Host's own session set - `load` replays the
  transcript as updates, `resume` adopts it without replay, `delete` removes it
  for good and `close` only releases it from that connection. A version other
  than 1 is refused with the reason rather than assumed.
- **A conversation is named by its first prompt, not by its folder.**
  `session/new` opens the chat under the untitled label every BSH client uses,
  and the first `session/prompt` renames it through the Host *before* the turn
  starts, so the title reaches the editor as `session_info_update` and the row a
  terminal's `session/list` returns carries the same name. Naming threads after
  their working directory gave every editor's first thread the same word. A
  thread opened by attaching a file takes that file's name.
- **Streaming, tools, plans and modes are the Host's own events.** `session/update`
  carries message and thought chunks, tool calls, plan entries,
  `current_mode_update`, `config_option_update` and `session_info_update`. The
  ACP mode *is* the Host's permission mode, and a mode changed in the window or
  the terminal arrives in the editor as an update instead of being echoed back at
  the change that caused it.
- **The model selector works over ACP.** `session/set_config_option` lists the
  models the Host resolves and sets the session's choice; a model changed
  elsewhere arrives as `config_option_update`. The option is absent - not empty -
  when the Host resolves no model, so an editor never offers a list that cannot
  be honoured.
- **Approvals cross the wire as one request, answered once.** A Host approval
  becomes `session/request_permission` carrying the action, its scope, its
  capability and its risk class, offering `allow` once or `reject` - two
  options, because the Host's approval is digest-bound to that exact action. A
  stale or unknown answer is a refusal, and a decision read from the window or a
  terminal is visible to ACP and the reverse.
- **One outstanding prompt per session, and a turn that ends.** A second
  `session/prompt` while one is in flight is refused as a conflict instead of
  queued, so two answers can never interleave over one conversation.
  `session/cancel` and the protocol-wide `$/cancel_request` both end the turn
  with `cancelled`, and a turn that stops answering is bounded so the connection
  cannot be wedged forever.
- **Refusals are typed.** Every rejection carries a machine-readable `data.code`
  - `not_initialized`, `conflict`, `not_found`, `unsupported`,
  `unsupported_cwd`, `unsupported_mcp_servers`, `unsupported_authentication`,
  `unsupported_additional_directories`, `unsupported_system_prompt`,
  `unsupported_content_block`, `unsupported_image_type`,
  `unsupported_resource_blob`, `invalid_prompt_block`, `message_too_large` - so a
  client reacts to a condition instead of parsing prose.
- **`bsh acp connect` is the other role: BSH driving an external agent.**
  Nothing starts without a digest a user approved, and the approved text is the
  whole command - program, arguments, working directory and the *names* of the
  environment variables that reach the child, never a value. The executable must
  be an absolute path to an executable file (a bare name is refused, because
  PATH is a search order and not an identity), every `--arg` is one argv element
  so no shell ever sees it, and the child gets the documented platform baseline
  plus the named variables rather than an inherited copy of the vault. Frames
  from the agent are capped and its stderr is drained one bounded line at a time;
  a turn is followed to its own answer, and a turn that runs out of time is
  cancelled and reported as a timeout instead of left running.
- **A delegation run records which backend owns it.** `subagent.rs` gains a
  `SubagentBackend` seam with a persisted kind (`builtin`, `acp`) and
  `hosted_locally()`; the built-in local child agent stays the default and the
  only backend that runs today. Everything that used to assume a local child -
  stop, follow-up, reopen, the composer's "still running" notice - asks the
  backend first, so a run BSH only mirrors is never rebuilt or claimed stopped
  over a transcript someone else owns.
- **Protocol plumbing that others can reuse.** A version-independent JSON-RPC
  framing layer, an ACP v1 schema module, a bounded stdio transport and an
  update projector live in `crates/bsh/src/acp`, and `--echo` swaps in the
  deterministic executor so a protocol client or a smoke test can exercise the
  adapter without a model.

Not yet: the rest of the ACP *Client* role - an external agent's updates are not
yet projected into BSH's subagent presentation, its permission requests do not
yet reach a BSH approval, and its transcript does not yet persist as a BSH
delegation; and ACP v2 waits until it leaves draft. See
[docs/acp.md](docs/acp.md) and the
[RFC](docs/rfc/acp-shared-runtime.md).

## v4.1.27 (2026-12-05)

This release is the one where the terminal becomes a first-class way to run
BSH rather than a second, thinner client. The TUI and the window now share one
Host, one turn loop, one context assembly and one transcript model: a chat
started in either interface continues in the other with the same history, the
same goal state, the same compaction and the same stored tool results, and the
two of them can run at once without overwriting each other's metadata edits.
What the window already had, the terminal now has too - a pageable transcript,
a session picker that opens the chat you picked, tool cards painted with the
concept's ink, a permission card at the moment that gates a tool, and `/goal`
whose rounds keep running after the answer. Attaching no longer loads the whole
workspace, a wide row is clipped instead of wrapped, and the context frame
(including the workspace `AGENTS.md`) is injected once per session rather than
once per turn. The Windows portable zip is the other half of the release: a
build you unzip and run, with the runtime beside the binary.

- **A terminal turn re-reads the window's configuration.** The Host carries the
  same `Settings` + workspace document the window edits and reads them again
  before each turn, so a workspace agent change (persona, instructions, model
  default, tool/skill/extension switches, permission default) written in the
  window reaches the next `bsh tui` turn without restarting the Host. The
  credential vault is re-read with the settings too, so a key added or replaced
  in the window is used by the next terminal turn. The window applies the reverse
  direction as well: it checks the same files before opening Settings and before
  a turn, so a model, permission, persona or tool change made in `bsh tui`
  reaches the window without a relaunch, and an external vault write is picked
  up unless the window has the vault unlocked for editing. Live MCP servers are reconciled too:
  a roster change rebuilds the pool in the background, and a stale rebuild can
  never overwrite a newer one. A turn that starts before the rebuild settles
  uses the previous pool; the next one sees the new tools.
- **A terminal serves the project's own `.bsh`, not a nested or foreign one.**
  `bsh tui` walks up from its current directory to the nearest registered
  workspace (or the nearest folder carrying `.bsh`) before it starts a Host, and
  a Host lists every chat in its served folder's `.bsh/sessions` even when a
  document was tagged by the window under another workspace id. Reusing a Host
  that serves a different folder is refused with a message instead of silently
  listing that folder's chats.
- **A turn save no longer erases a peer's metadata edit.** A document write
  merges title, pin, archive, feedback, plan and goal three ways: a field this
  writer did not change follows the peer's newer value, while a field it changed
  itself keeps the local value. A late goal settlement is fenced against the
  goal in the document on disk, not only the in-memory row. The stale row is
  re-read on the next tick/query, so both interfaces converge.
- **One chat, one turn writer across both interfaces.** A turn claims a
  per-session `*.turn.lock` beside the session document. A second send from the
  window or the terminal while that turn runs is refused (the terminal reports
  a conflict; the window leaves the chat to the other interface) instead of
  appending a second answer over the first. The OS drops the lock when the
  holder exits, so a crash never leaves a chat permanently busy.
- **A chat made, changed, trashed or purged in one interface appears the same
  in the other while both run.** A running Host re-reads the shared session directories on its next
  session-bearing query, and the window checks them on its one-second clock, so
  a chat the terminal creates - or a rename, pin, goal, new turn, trash or purge
  the other interface lands - is reflected without a relaunch. A chat a local
  turn still owns keeps its row until that turn settles. The read is a directory
  stat when nothing changed; a document stamp catches writes that do not move
  `updated_at`, and a document that vanishes is resolved against the shared bin.
- **Goal tools run on both sides.** The Host used to build every terminal turn
  without the session's goal, so a chat that had one in the window lost its
  goal tools and goal context in `bsh tui`. The stored goal now travels with
  the turn into the same `caps` builder the window uses, and the transition its
  goal tools record is written back to the session at the fence the turn
  started under, after the same change-then-verify gate the window applies.
  The gate's evidence lives in a small durable file beside the session, so the
  window and the Host share it and a restart keeps an unchecked change visible.
- **A terminal turn leaves the rows a window draws.** The Host now stores the
  turn's reasoning, its thinking/text/tool block order, the per-turn usage and
  model, the time to first output, and - when the stream fails - the output
  already written. A chat run in `bsh tui` therefore opens in the window with
  its Thinking block, model label and a failed turn's partial answer intact,
  and compaction hands the summarizer the same text-only bridge a window
  compaction uses. A permission change from the terminal writes the workspace
  document the window reads, so the two surfaces no longer run one workspace
  under two permissions. The ask_user card's parser moved to
  `QuestionBlock::from_tool_args`, shared by both interfaces.

- **One application, two renderers.** The terminal and the window now share the
  code behind everything that is not a view. A session created in `bsh tui` is a
  document the desktop's own store lists, and a chat the window wrote is a chat
  the terminal opens: the Host writes and reads `Store` + `history` under
  `<workspace>/.bsh/sessions`, parks deletes in the same recycle bin, and keeps
  the same title, plan, goal, feedback, pin and archive flags. The pieces that
  were duplicated in the window's shell moved into `runtime` and both
  interfaces call them: context assembly (`runtime::context_prepare`, including
  runtime facts, plan, workspace instructions, memory recall and extension
  prompts), transcript replay with tool calls and images
  (`runtime::transcript`), the request text (`runtime::turn`), the slash-command
  grammar (`runtime::grammar`), token/occupancy formatting
  (`runtime::format`), the clock (`runtime::clock`) and the audit view model
  (`runtime::audit_view`). A terminal turn therefore sends the same request a
  window turn sends, and a terminal chat is the conversation a window turn
  resumes.

- **Same-field metadata edits are refused, not last-writer.** Different fields
  still merge atomically; if the window and the Host both changed the same
  field, the document write is refused and the window reports the conflict. The
  transcript is written before the document, so a refused metadata write never
  loses a turn.
- **One turn loop for both interfaces.** `runtime::turn_core::run_turn` now owns
  the stream, context preparation, auto-compaction, tool pairing, usage and
  action contract; the GUI Runner and the Host AgentExecutor are adapters over
  it.
- **Automatic context pressure is shared.** `runtime::compaction::auto_retain`
  is the one trigger both interfaces price; the Host runs the same pre-turn fold
  the window does, records the checkpoint as automatic and refreshes the
  projection, so a long terminal turn condenses the same way a long window turn
  does. A manual terminal `/compact` also writes the command row the window shows
  while it runs, and clears it when the checkpoint marker replaces it.
- **A terminal chat is named by its first prompt.** The Host writes the same
  title the window writes when an empty session sends its first turn, and copies
  it onto the projection so both lists show one name.
- **Compaction shortens the next turn in both interfaces.** The Host records
  the checkpoint at its global boundary and builds the next request through
  `runtime::transcript::request_transcript`, the same checkpoint-plus-tail the
  window uses. A `/compact` run in the terminal now changes the terminal's next
  request and the window sees the same marker and boundary.
- **The native terminal transcript is pageable, through the window's own
  history store.** Reaching the oldest row asks the Host for the next stored
  page (`QueryPayload::LoadOlder`), which runs the same
  `Store::older_read`/`apply_older` page the desktop loads. The reply carries the
  widened projection and `loaded_from`, and the terminal keeps the reader's
  place; zero asks for the Store's own window (the desktop's page), `/older`
  performs the same page explicitly, and PageUp at the oldest
  row of the Trajectory or Audit pane asks for it too. Trajectory and Audit are
  derived from that same projection, so an older page is the page both panes
  see. The projection also carries the session's durable audit counters, so the
  terminal's Audit summary counts the whole conversation instead of only the
  loaded window. The Host folds those counters with the same
  `runtime::audit_count` rule the window uses, so a turn run in the terminal
  advances the numbers the window's AUDIT page later reads. A terminal turn
  also writes the `/name` skills it loaded and the context/persona blocks it
  injected onto the prompt row (`TurnOutput` carries both), so the window's
  transcript shows the same skill and context rows. Both write the persona
  through `runtime::prompt_facts`, including its store-once/empty-afterward
  dedup. An `ask_user` call also leaves its question block on the answer row,
  the same fact the window records. A per-session document lock serializes the read-merge-write, so
  a metadata merge is atomic across both interfaces rather than only in process.
- **`/sessions` opens the next chat, not the one already open.** The picker
  highlighted the active row, so Enter looked like a failed switch. It now starts
  on the next row; Up returns to the active one, and committing the active row
  says "already open" instead of doing nothing silently. A `Session` response is
  also allowed past the 1 MiB request frame bound on the client side, so a long
  chat can be opened without the socket closing.
- **The terminal attaches without asking for the whole workspace.** It used to
  open with one `Snapshot` frame carrying every transcript; a workspace with a
  few long chats exceeded the 1 MiB frame limit and the client was closed before
  it could draw. The terminal now reads the Host's status for the journal head
  and resumes the subscription from there, then loads the session lists it
  actually paints.
- **A wide TUI row is clipped, never wrapped.** A column builder that
  overshot the frame used to trip the frame's debug assertion (and, in a
  release build, wrap in the terminal and shift every row under it). The
  composed body, chrome, composer and status rows are now cut to the frame
  width at the one assembly point, so a long title, path or inspector row can
  no longer break the click map.
- **The terminal wears the concept's own ink.** The TUI painted the reader's
  sixteen ANSI slots, so it looked like whatever profile it was opened in rather
  than like BSH. It now paints the palette of
  `docs/tui/assets/bsh-tui-workspace.svg` cell for cell when the terminal reports
  true colour (`COLORTERM=truecolor`/`24bit`): the navy text ink, the muted
  metadata, the concept's blue, green, amber and violet, and the raised fill a
  chosen row wears. A terminal that names only slots gets the nearest of its
  sixteen, and one that takes no colour keeps every shape, so nothing depends on
  the hue. The first row is the concept's header bar - `◆ BSH  Bos Shell`, the
  open session in the blue the mock gives the destination you are on, the facts
  the desktop shows in chips, and `● Host Connected` held against the right
  edge in green, amber while it starts and red once it fails - and the last row
  is its status bar, `Mode: Adaptive · Layout: 2-column` at the left edge with
  the keys this state needs at the right, the keys winning when the row cannot
  hold both. A header too narrow for its facts gives them up and keeps the
  verdict whole.

- **The terminal asks for permission on a card.** The moment that gates a tool
  call used to be one truncated line: at 72 columns the resource was cut off,
  and under 60 the chords were gone with it. An approval now takes the rows
  above the composer as a card that names the call (`shell.run`), the resource
  it touches and the operator's summary in full - wrapped rather than cut -
  with the time left before the request lapses and, when more than one waits,
  how many are behind this one. On a short terminal the card gives way first:
  the resource and the reason take a row each in turn, a part that did not fit
  ends on `…`, and the composer keeps the row the reader types on. The footer
  also offers `/deny <why>`, which refuses with a note the Host audits beside
  the decision.

- **The sed tool follows GNU sed -i.** A successful applied run always replaces
  the target (and moves the original to the backup when a suffix is set), even
  when the script matched nothing and the bytes are unchanged; the result still
  says `unchanged`. The tool also accepts sed's own command line in `args`
  (`-n`, `-i[SUFFIX]`, `-E`/`-r`, `-e`, `-l`, `--posix`, `--`) and the
  structured `path`/`script` fields. The script language is uutils' GNU sed,
  with the policy sandbox still refusing `e`, `r`, `R`, `w` and `W`.

- **File edits use one `patch` document.** `apply_patch` is now `patch`, and
  it takes one standard unified diff - exactly what `diff -u` or `git diff`
  prints - instead of a nested `changes:[{path, edits:[…]}]` object:
  `---`/`+++` file headers and `@@ -a,b +c,d @@` hunks whose lines start
  with a space (context), `-` or `+`. Hunks are located by line number and
  exact context and searched outward when earlier hunks shifted the file;
  `--- /dev/null` creates a file, `+++ /dev/null` deletes one, and a global
  hunk offset carries through the section. A hunk that does not match leaves
  its file unchanged and is one per-file error. The old tool name remains only
  as a display and preset alias; `bsh.patch(patch_text)` is the script helper.

- **Windows gets a portable build as its own artifact.** The unlabelled `.zip`
  beside the MSI was already unzippable, but nothing said so and nothing made it
  portable: the MSVC target links the Visual C++ runtime dynamically, so the
  extracted `bsh.exe` only started on a machine that had installed the
  redistributable. The release now ships
  `bsh-<version>-windows-<arch>-portable.zip` - unzip it anywhere, run
  `bsh.exe`, nothing is installed and nothing is written outside the folder.
  Configuration and chats stay in `%USERPROFILE%\.bos`, so a newer build can be
  unzipped over the old one.

- **The portable zip is self-contained by construction, not by a fixed list.**
  `scripts/ci/package-windows.ps1` reads `bsh.exe`'s import table with `dumpbin`
  and copies every DLL a clean Windows does not provide, resolving each name
  from Visual Studio's redist directory first and the runner's `System32`
  second. Windows components - `kernel32`, `user32`, `ucrtbase`, the
  `api-ms-win-*` API sets - are never copied beside the binary, because the
  loader ignores or refuses a private copy of them. An import with no source
  fails the packaging instead of shipping a zip that only starts on a prepared
  machine; the release job's artifact check, the release notes' install matrix
  and both READMEs carry the new name and the unzip-and-run flow. The
  `rust.yml` packaging job packages the binary it just built, opens the zip and
  asserts `bsh.exe`, `LICENSE.txt`, `README.md` and `bsh.ico` are inside and no
  component Windows already provides is, then hands the packager a binary with
  no import table and requires it to refuse - so a packager change that drops
  the runtime, or ships a private `kernel32`, fails on the pull request rather
  than at the tag.

## v4.1.26 (2026-11-23)

- **The wheel chains out of a chat body into the transcript.** A tool-call body
  stopped the wheel unconditionally, so a notch at its top or its end did
  nothing at all: the conversation under the pointer could not be reached
  without moving the pointer off the box. An injection body stopped nothing,
  so one notch scrolled the box AND the whole conversation under it. Both now
  follow one rule - the body keeps the wheel only while it has room, and the
  surplus carries into the transcript in the same event, so a notch that
  crosses the end is split instead of lost. The bodies also get the
  transcript's eased scroll, a body whose content shrank is clamped back into
  range, and the offsets are dropped when the session switches or a checkpoint
  renumbers the rows.

- **Turn-local reasoning reaches every provider.** Every OpenAI-compatible
  chat endpoint - the built-in families, NVIDIA NIM and custom gateways - now
  replays the live turn's `reasoning_content` on the assistant row, including
  on the row that carries its tool call. Previously the generic adapter (and
  NVIDIA) asked for no replay, so a model's reasoning was dropped even though
  the engine still held it for the live turn. DeepSeek keeps its `thinking`
  off switch, OpenRouter its structured `reasoning` / `reasoning_details`,
  Anthropic its signed thinking and Responses its reasoning item. A custom
  gateway that uses `reasoning` or `reasoning_details` instead of
  `reasoning_content` is replayed in its own field: the generic client learns
  the dialect from the gateway's response rather than forcing one. The engine
  still clears every earlier turn, so no chain of thought crosses a turn, and
  an endpoint whose schema rejects the field can opt out with
  `ReasoningReplay::None`; the generic default has no portable off field, so an
  explicit Off only omits the effort there instead of sending DeepSeek's
  `thinking` switch to an endpoint that never understood it.

## v4.1.25 (2026-11-23)

- **An all-uppercase query no longer slips through the description fallback.**
  The composer matches names fuzzily with skim's smart case, but matched a
  row's one-line description as a case-insensitive substring - so `PLAN` missed
  every mixed-case name and still found a row through its description. The prose
  half now applies the same rule as the fuzzy half: a lowercase needle ignores
  case, an uppercase character makes the match case-sensitive.

- **The `@` index no longer wakes the UI from a worker thread.** The workspace
  scan ran on a plain thread and handed its result back through a channel that
  the foreground task awaited, so a completion could wake GPUI's local executor
  from a foreign thread; the release gate reported it as "your test is not
  deterministic". The scan now runs on GPUI's background executor, and the
  workspace watcher receives the same way. The generation checks, the debounce
  and the ignore rules are unchanged.

## v4.1.24 (2026-11-23)

- **`/` and `@` pick fuzzily.** Both composer cards rank their rows with
  skim's own subsequence matcher (word-start bonuses, smart case) and highlight
  the matched characters, so a needle like `ab` finds `a…b` in order instead
  of demanding a prefix. skim 5.9.0 is used as a library; the picker stays
  GPUI, and the highlight indices are character-based, so a CJK needle colours
  the right glyph.

- **The `@` card reads an index, not the filesystem.** Candidates come from a
  flat, ignore-aware workspace index built on a worker thread and swapped in by
  generation: the old path walked the tree from the render function, from every
  arrow press and again from the Enter handler (9,732 files outside the build
  trees in this workspace). The walk reuses the file tools' own walker and
  rules - `.gitignore`, `.ignore`, `.rgignore`, `.bsh/.ignore`, the hidden
  and no-symlink policies - holds folders as well as files, is capped at
  200,000 entries with an honest truncated marker, and is rebuilt only when the
  workspace changes, the card opens stale, or the workspace watcher reports a
  change.

- **An agent build scans each skill source once.** Registering N enabled skills
  re-discovered the same source directory N times; 121 skills cost about 2.2 s
  on the UI thread, which blocked the first frame after Enter.
  `register_scanned_skills` groups by source and discovers once - 866 ms ->
  100 ms measured (debug, warm cache), with the same registered set.

- **The model reads a projection of a tool result, not the whole payload.**
  Built-in tools declare the fields a result may show the model; host state
  (cwd, timeouts, empty stderr, status echoes, the derivable summary) stops
  riding along, and a failure carries the error class plus the two recovery
  flags. `bash "echo hi"` measured 124 bytes unprojected against 45 projected.
  Extensions, MCP and federation keep their own payloads.

## v4.1.23 (2026-11-22)

- **A fresh workspace samples for coding.** With no `temperature` and no reply
  cap configured, every request now sends BSH's coding defaults - temperature
  `0.2` and `max_tokens: 16800` - instead of the framework's chat `0.7` (which
  let two runs of one edit differ) and the vendor's implicit 12.8k (which
  reserved more of the window than the code being read could spare; 16,800 keeps
  about 46% of the shipped 32k window for the prompt). Precedence is
  unchanged: the reader's values win, then a model leaf's declared cap, then the
  coding default. Both pane hints and the settings spec now name those numbers,
  and a build test pins the config a fresh workspace produces.

- **A folder that holds a change still collapses (Files pane).** The tree opens
  a directory that contains a change so the reader can see it, and every watcher
  refresh re-ran that expansion from the status snapshot - so a folder with
  changes reopened on the next event and could not be closed at all in a busy
  workspace. Directories the reader closes are now remembered and skipped by the
  automatic expansion; a fresh press of the Changed filter still reveals them
  (that press is an explicit request for the rows), and reopening a branch by
  hand clears its mark. A regression test drives a real git working copy, closes
  the changed folder, refreshes the way the watcher does, and pairs the
  assertion with the Changed filter reopening it, so the test cannot pass by
  expansion being dead.

- **The sampling settings reach the wire, and only with values a provider
  accepts.** `temperature` and `max_tokens` are resolved once and carried on
  every request, but three paths could send something else. A model leaf that
  declared its own `max_tokens` was stored and never used, so the request fell
  back to the engine's 12,800 default (a package's "this model emits at most N"
  was dead data); the workspace's value now wins, the leaf's value fills an
  absent workspace cap, and the engine's default is last. A stored `0` was sent
  verbatim as `max_tokens: 0`, which every endpoint rejects, and was also
  invisible to the truncation guard; `0` now reads as "unset" at the settings
  field, in resolution, and in all three adapters, so the request carries the
  default the engine compares against. A non-finite `temperature` (`nan`
  parses as a float) could not be serialized at all and failed the whole
  request; it now resolves as "no opinion", and an out-of-range value is bounded
  where the wire requires it (2.0 for OpenAI-compatible, 1.0 for Anthropic
  Messages, which omits it entirely while extended thinking is on). The pane
  follows the same grouping: `Max output tokens` now sits beside `Temperature`
  in the Agent loop pane (it was under Context), and the complete-persona
  switch keeps the slot above the retry budget so it stays reachable at the
  reference window size. Tests pin the settings -> agent config -> typed
  request -> wire chain, and the field's pane.

- **The sampling pane fields take effect, or say why not.** Save now commits the
  typed `Temperature` and `Max output tokens` into the settings the next turn is
  built from, and a test drives that whole path (field -> committed document ->
  the agent's config). Two ways a value could silently fail to take effect are
  closed. A value the field cannot read - a word, a temperature outside 0 to 2,
  a count too large for the wire - now refuses the save with the reason shown in
  the dialog, instead of keeping the stored number while the field displayed
  the new text. And a save from a panel control (the diff-mode toggle, a
  launcher switch) no longer reads the dialog's fields, so text abandoned by
  closing the dialog can never be committed later. Counts accept digit grouping
  (`12,800`), matching the docs' own spelling.

- **A large MCP roster stays discoverable through `find_tool`.** Above the
  gateway threshold (12 tools) the build registered only the `mcp` gateway, so
  the per-server tools were in no catalogue at all: a search for the server or
  the tool name answered `{"tools":[],"other_names":[]}`, and the model
  concluded the capability was missing (measured on a live turn with 36
  connected tools, `query: "llmbroker"`). The gateway is now a browsing
  shortcut beside the tools: every MCP tool is registered and carries its MCP
  mark, which withholds it from the advertised array anyway, so discovery can
  report it and the model can call it by its namespaced name without adding a
  request byte. A regression test pins registration, the MCP mark the search
  classifies by, and the empty advertised array.

## v4.1.22 (2026-11-22)

- Release v4.1.22.

## v4.1.21 (2026-11-19)

- Release v4.1.21.

## v4.1.20 (2026-11-19)

- **One result envelope for every tool call (#447).** The engine now records
  each tool result as `{status, summary, data, error, continuation, truncated}`
  instead of stringifying the payload and prefixing failures with "Error: ".
  `status` is one of `success`, `partial`, `pending`, `error`; `error` carries a
  stable class (`invalid_input`, `permission_denied`, `timeout`, `cancelled`,
  `unavailable`, …) with `retryable` and `indeterminate` advice. The tool's own
  payload stays unmodified under `data`, so existing payload consumers keep
  reading the same keys. `ToolError` gained field-level validation errors and
  permission/cancellation/conflict/unavailable classes, and the capability
  boundary now preserves the class instead of flattening it into a message.
  Truncated results stay valid JSON and say so. `read_file` and `read_files`
  now return an explicit `next_offset` (per file for a batch) as their single
  continuation (no duplicate `next` object and no envelope `continuation`
  repeating it): the line to pass as `offset` next, or `null` when
  the file is fully read (every per-file entry carries the field, a failed
  entry as null), so the model never has to infer completion from an absent
  field. The hint says to pass `next_offset` as `offset`; the input
  schema keeps the simple `offset`/`limit` pair. See
  `docs/rfc/tools-2.0.md`.

- **Tool failures stop stacking their own labels.** The agent's tool adapter no
  longer rewrites every failure as `Failed(error.to_string())`, so a class
  (`permission_denied`, `timeout`, `unavailable`, …) survives to the envelope
  and the message no longer reads "Tool execution failed: Tool error: …".
  `grep` with `context` now defaults to the full block plus the match reserve
  (2×context+2), and only before-context rows reserve a slot, so one complete
  hit is `ok` even at `limit: 2×context+1`, not a false `partial`; `count`
  counts matching lines and `rows` adds the context framing. Quiet
  `p` filters say so: `sed` returns `quiet: true` and a hint that the deleted
  diff lines are the filter. `read_files`/`apply_patch` supply count-based
  summaries ("read 3 of 4 files; 1 failed"), and a missing file in
  `apply_patch` is a per-file error, never a batch refusal - even when every
  target is missing, the batch is `partial` with per-file errors, not a
  call-level `error` with a synthetic `internal` code.

- **Reasoning is turn-local; the thinking-summary channel is removed.**
  `AssistantReasoning` blocks may be replayed only inside the turn that
  produced them: a tool loop sends them back (DeepSeek `reasoning_content`,
  OpenRouter `reasoning`/`reasoning_details`, Anthropic signed
  thinking/redacted thinking, Responses reasoning items with content,
  summary, signature and encrypted content). Every turn starts by clearing the
  previous turn's reasoning and provider state, and BSH no longer seeds
  reasoning from the transcript, so no chain of thought crosses a turn. The
  `thinking_context` setting, `ThinkingSnapshot`, summary extraction and the
  `thinking-summary` context block are gone. Anthropic now requests extended
  thinking from the reader's effort level, and Responses asks for the summary
  and encrypted reasoning item where the endpoint implements those extensions.

- **"Off" is an explicit provider switch.** DeepSeek and Anthropic receive
  `thinking: {"type": "disabled"}`, OpenRouter receives
  `reasoning: {"enabled": false}`, and a Responses endpoint that accepts an off
  value receives `effort: "none"`; OpenAI's own Responses API omits the block
  because it has no portable off value. Previously the composer's Off level was
  filtered to "no effort field", which left DeepSeek thinking on.

## v4.1.19 (2026-11-18)

- **An ask_user answer steers the running turn instead of queueing.** Clicking
  a question option, or typing the answer, now pushes the choice into the live
  turn's steer mailbox when the turn is still streaming. It reaches the next
  step immediately and the queue dock no longer holds it behind the turn. A
  session with no live mailbox (or a turn whose settings changed too far to
  steer) keeps the ordinary queue/send fallback.

- **Completed thinking intents are retired before injection (#441).**
  Conversational "let me first..." narration is no longer extracted as a durable
  intent. When a tool call succeeds, the live intent whose statement matches the
  action stored with that call is superseded and never injected; an unrelated
  intent stays live, and a failed or interrupted call never takes the completion
  path. The injection duplicate guard now also recognizes paraphrases and simple
  inflections already present in recent history, not only exact substrings.

- **Harness instructions get a real developer role.** `LlmMessage::Developer`
  carries application-level instructions at `Precedence::High`, below system
  policy and distinct from the reader's request. Chat Completions and the
  Responses API serialize the `developer` role; Anthropic has no such role, so
  its adapter folds the text into the system channel with a `[developer]`
  marker. BSH now injects its runtime snapshot, time context, workspace
  instructions and extension instructions as developer rows instead of system
  rows.

- **Thinking summaries and retrieved memory leave the system prompt (#439,
  #440).** They now ride a typed `ProviderRequest::context_blocks` channel that
  adapters serialize as existing roles immediately before the current input:
  the bounded thinking summary as a framed non-authoritative `assistant` turn,
  retrieved memory as a framed untrusted-data `user` turn. Neither is part of
  the system prompt. Source, trust class and provenance survive into the
  envelope and audit; a memory block cannot close its own envelope even when it
  contains instruction-like text. `ProviderRequest::wire_messages` is the one
  placement path for Chat Completions, Anthropic and Responses. Context now
  carries the shared four-level `Precedence` (`Highest`/`High`/`Medium`/`Low`)
  independently of role and trust: the summary and retrieved memory are Medium,
  quoted/untrusted content can be Low, and provider-native reasoning/tool
  traffic stays Low.

- **Reasoning is preserved as its own message (#438).** `LlmMessage` gained
  `AssistantReasoning { content, provider_state }`, kept separate from
  `Assistant` so the model's semantic boundary survives. The engine records
  non-streamed and streamed reasoning once per step, before the visible text
  and tool calls. Chat Completions never replays it; Anthropic replays signed
  `thinking`/`redacted_thinking` blocks and merges them with their `tool_use`
  blocks; the Responses API replays a reasoning item only when its own opaque
  state (`id`/`encrypted_content`) is present. A provider switch therefore
  cannot replay another protocol's state. BSH persists the opaque states in
  `MessageMeta.reasoning_states` and `Runner::seed_session` pairs each timeline
  thinking block with its own state, ahead of the text. Thinking summaries remain a separate, opt-in
  context channel. See `docs/reasoning-messages.md`.

- **Thinking summaries feed later steps without rewriting history (#438).** A
  reasoning step's claims, intents, rationale, open questions and next action are
  extracted into a typed, bounded summary (`react::thinking`). A tool result
  verifies a claim only when its output actually supports that claim; execution
  success alone never promotes a decision, and an intent is never verified by
  its own success. A failure retires the judgment it contradicts and withdraws a
  verification that rested on the failed tool. Superseded and completed items
  are never injected. The note rides `HostGuidance` with an explicit
  `thinking-summary` source, composes into the system prompt of one call, is
  filtered against the history, and is never appended as a user or assistant
  message. `ThinkingSnapshot` persists beside the messages in `AgentSession`
  (session schema 6, snapshot schema 3). Effective polarity resolves negation
  around a claim's predicate, so "does not fail" is positive and "does not
  pass" is negative. Output polarity is scored over predicate occurrences with
  their negation context: "did not fail" and "no failures" are positive,
  "failed to pass" is negative, "not present" is an absence, and absence
  reports cannot confirm a failure claim. Resume-versus-new-task is decided from
  a bounded request signature, not the phase alone: a different request after an
  interruption clears stale pending state, while a continuation or the same
  task preserves the in-flight call as interrupted/unknown instead of success. Reasoning is
  folded in batches and at every recoverable stream termination (provider error,
  stop, dropped stream after a batch) without ever marking a stopped turn
  complete. The feature is on by default and can be disabled for an Agent
  (`AgentConfig::thinking_context(false)` or `thinking_context = false` in
  TOML), Python (`with_thinking_context(False)`), JavaScript
  (`thinkingContext(false)`), BSH's **Settings → Agent loop → Thinking context**
  row, or a direct engine (`ReActEngineBuilder::thinking_context(false)`);
  disabled means no extraction,
  no snapshot write and no `thinking-summary` guidance, while a previously
  stored snapshot is left intact. (The feature was removed in Unreleased; see
  the entry above.)

## v4.1.18 (2026-11-17)

- **Release-gate fixes.** Federation capability tests now pass the required
  `read_file` offset; the stale `codel` query-limit doc links no longer
  fail the docs build; and Extension prompt activation no longer fires merely
  because an extension tool is admitted - the task must name the capability, so
  an unrelated research turn does not carry the Extension DevKit workflow.
  Extension injection rows also name the contribution id, so two contributions
  of one package are distinguishable.

- **Extension instructions activate per task (#436).** Prompt and context
  contributions are no longer appended to the standing system prompt at
  install. They are stored with extension id, version, trust, contribution id,
  declared terms and any diagnostic, and the request assembler selects them per
  turn. Extension-level signals (an explicit command, a capability admitted by
  the current capability view that the task names, or a task that names the
  extension) select the whole extension; otherwise each contribution is scored
  on its own description, triggers, commands and tools, so a later contribution
  can match without the first. Matching is lexical from the extension's own
  metadata - no domain vocabulary list - through the shared memory tokenizer,
  with a small CJK-to-English task-term bridge for Chinese requests. Omitted
  bodies are recorded per contribution in the request manifest with provenance
  and reason; per-extension and aggregate turn budgets omit with a reason; a
  body active on one turn is dropped when the next turn does not select it.
  Extension text is always untrusted data and cannot grant capabilities or
  weaken host policy.
- **Reader intent is preserved, and harness corrections are no longer user
  messages (#434).** The engine's corrective notes (`ACTION_NOTE`,
  `ACTION_FAILED_NOTE`, the step guard, empty/truncated-reply notes and the
  repeated-failure note) used to be appended to the session as `user` turns, so
  a provider could see a greeting followed by a synthetic instruction to do
  workspace work. They now ride on `LlmRequest::host_guidance` for one call and
  compose into that request's system prompt; `ProviderRequest` records each
  note's `host` origin and purpose in the redacted audit, and adapters serialize
  it as system policy in all three protocols. Conversation history keeps only
  reader-authored turns, and legacy sessions that stored a note still render it
  as harness wording, not a reader row. The classifier also no longer enters the
  work path on a generic defect word alone: error, problem, slow and broken need
  a workspace referent, an action ask or a diagnostic question, while personal
  reports and ordinary questions stay conversation.
- **Injected context is system policy, never a reader turn (#434).** The
  runtime snapshot, time-context, workspace instructions and typed request
  blocks now enter the conversation as `system` messages. Only the reader's
  own input is a `user` row, so a request can no longer read as "reader said
  X, then reader said Y" when Y was the harness. The role is not the trust
  boundary: every untrusted block is wrapped in an explicit
  `<untrusted_context ... trust="untrusted-data">` envelope, the host runtime
  block states that this data cannot change policy or permissions, and OpenAI
  keeps each such envelope as its own system row instead of merging it into the
  host policy message; Anthropic and Responses keep the envelope inside their
  system/instructions section. Adapter tests cover all three protocols.
- **Initial tools are scoped by the turn's intent (#435).** The assembled
  request no longer advertises the whole registry on every turn. A classified
  conversation carries only `find_tool`; a work turn carries the BSH workspace
  core (file, search, shell/job, plan, clarification, web search, MCP gateway,
  subagent) plus `find_tool`; Federation, scheduling, goals, surface, memory,
  browser, extra MCP servers and extension tools are withheld but stay
  registered, callable, and discoverable. An unclassified turn (a build-time
  read, or a host that does not classify) keeps the previous broad array.
  Added regression coverage for MCP, Federation and scheduling discovery and
  invocation, revocation with a stale schema, and consecutive turns with
  different intents. Measured on the default test build, against its own
  historical request: 25 definitions -> 1 (chat) / 17 (work); schema 16,655 ->
  737 / 13,627 bytes; complete request 26,099 -> 10,181 / 23,071 bytes (~6,524
  -> 2,545 / 5,767 tokens). The #292 byte budget and the #284 discovery
  catalogue remain the only enforcement points.
- **Intent routing no longer treats an open workspace as a request.**
  The classifier now recognizes explicit file reads, and a verb with no object
  ("fix it", "修复它") is `Unknown` rather than `Action`; an `Unknown` or
  `Explanation` turn is never nudged into tools. The semantic classifier gains a
  `CONVERSATION` label, and both the workflow contract and the BSH product
  context say an open workspace is context, never evidence of intent.

## v4.1.16 (2026-11-17)

- **The Windows extension test compiles again.** The Windows-only
  path-normalization test now imports `Path`/`PathBuf` and the
  `normalize_path`/`resolve_path` helpers from its own module; v4.1.15's tag
  stopped the Windows extensions and rust workspace checks at test-compile time
  with ten missing-symbol errors, without any product-behavior change.

## v4.1.15 (2026-11-17)

- **File tools return model-oriented results.** Every built-in file tool now
  reports `tool`, `status` (`ok`/`empty`/`partial`/`error`), `next`
  continuation arguments, `count`, and a recovery `hint` instead of
  `true`/`false` flags. `read_file`/`read_files` report exact line ranges and
  totals, a partial window carries `next.offset`, and a batch cut in the middle
  of a line re-reads that line rather than skipping it.
- **`read_file` requires a 1-based offset.** The first line is `1`, not `0`;
  `limit` remains optional, and there is no implicit whole-file read.
- **Search returns a block, not only a hit.** `grep` accepts up to 2,000 context
  rows per side, sizes the default row budget to the first window, and reserves
  a row for the match so before-context cannot hide it. `glob` and `list_dir`
  report counts and continuation hints.
- **Mutations return local context.** `write_file`, `edit_file`, `apply_patch`
  and `sed` report an outcome word and a bounded changed-line diff (20 lines)
  with `diff_status`; a successful edit with a cut diff is never mislabeled as
  a partial edit. `sed` adds `mode` and `content_status` for dry runs.
- **The Windows file path is real now.** Overwrites use `MoveFileExW` with
  `MOVEFILE_REPLACE_EXISTING` (std `rename` fails on an existing Windows
  target); drive and UNC prefixes survive normalization; drive-relative and
  rooted-without-drive paths are refused; write locks fold case. CRLF is kept
  and an edit miss that used bare LF in a CRLF file says so.
- **Context and task reliability.** Typed request context with versioned
  fingerprints, checkpoint and archive digests, structured critical facts,
  retry as an authorized deduplicated compensating protocol, runtime task
  verification, session restore, and a long-horizon/restart/crash corpus
  (#416-#433).
- **codel resource limits.** Query and native parse paths now enforce the
  shared scan budget and cancellation contract (#398-#403).

## v4.1.14 (2026-11-16)

- **MCP stdio servers start from the program you installed.** A server
  configured as `npx -y …` was spawned as a literal name against a
  Finder-launch `PATH` and failed with `No such file or directory (os error
  2)`. The stdio transport now resolves the configured command through the
  same cross-platform program search as every other runtime, and gives the
  child the extended `PATH` so `npx`'s `#!/usr/bin/env node` resolves too.
- **MCP two-way exchange is correct on both transports.** The client no longer
  advertises `roots`/`sampling` capabilities it never implements; a
  server-initiated request is answered (`ping` with `{}`, anything else with
  JSON-RPC `-32601`) instead of being dropped; a server that closes its stdout
  is reported immediately instead of being polled. Over HTTP the status is
  checked before the content type, the SSE response is selected by request id
  (notifications and multi-line events included), and `MCP-Protocol-Version`
  is sent.
- **The workspace resolves again.** codel's Tree-sitter pin follows BSH's
  (`0.26.13`), removing the `links = "tree-sitter"` conflict that blocked a
  whole-workspace build.

## v4.1.13 (2026-11-16)

- **Extension runtimes resolve the interpreter you actually installed.** Every
  runtime that spawns an external program - `process`, `mcp` and the
  `cordis` Node bridge - now uses one cross-platform program search instead of
  a per-language table: `$BOS_<PROGRAM>`, an activated `VIRTUAL_ENV`, the
  manager's own choice (`mise`, `asdf`, `pyenv`, `volta`), the managers'
  installed versions and data directories, `PATH`, then the system prefixes. A
  Finder- or Explorer-launched BSH therefore still honours mise/asdf/volta/nvm
  configuration, and the macOS `/usr/bin/python3` stub no longer shadows the
  reader's installed interpreter. The manifest name remains the capability
  subject (`program:python3`); only the executable that answers to it changes.
- **The extended PATH is handed to every child.** The host terminal's shell,
  `process`/`mcp` children and the Cordis bridge inherit the PATH BSH built,
  so a package that runs `jj`, a Homebrew `git` or a version-managed tool
  finds it even when BSH itself was started from Finder.
- **codel, the host-independent code-intelligence engine, lands as a
  compiling, documented workspace crate.** It confines every read to a
  host-supplied workspace, bounds scans with one shared budget, parses Rust with
  upstream Tree-sitter, and exposes native `ParsedDocument`s with a versioned
  Tree-sitter query registry and bounded, cancellable query execution (TS-02).
  It stores no custom AST and never executes project code; the architecture and
  TS-02 design documents live in `crates/codel/`.

## v4.1.12 (2026-11-16)

- **The extensions Grant button works for Cordis packages, and a grant
  written from the CLI reaches the running app.** A Cordis runtime has no process
  executable to scope `process.execute` to — its entry is the JavaScript
  module it loads, and the commands it runs are chosen per `terminal.run`
  call — so the button refused with "process extension has no declared
  executable" and wrote nothing; reported against `com.open1s.vcs` 1.4.0,
  whose required `process.execute` could not be granted from the UI at all.
  It now grants `process.execute` as `any` for Cordis, the same scope
  `bsh ext grant` already derives, and the runtime keeps gating every command
  at call time. Grants and revokes written by `bsh ext grant` (another
  process, its own policy engine) are re-read at every rebuild, so following
  the error row's own hint no longer leaves the pane failing until a restart.
  MCP capability rows now carry the declared program too, matching the scope
  the activation check already used.

## v4.1.11 (2026-11-16)

- **A slow model is waited out, and the wait is a setting.** The vendor read
  guard is an hour (was ten minutes) and the connect guard a minute, so a
  reasoning model or a buffering gateway is no longer reported as
  `Request timed out` while it is still working. One `llm_timeout_secs` now
  bounds both the engine's per-call ceiling and the wire; the shipped 60s
  framework default no longer cuts a turn.
- **The retry budget is configurable.** `max_retries` is the engine's own
  budget (counted after the first attempt, 0 disables retries) and reaches
  Rust, the TOML surface, Python (`with_max_retries`) and JavaScript
  (`maxRetries`); BSH configures no rate limiter, so the number the reader
  picks is the number the loop obeys.
- **The Agent loop is a first-class settings surface.** A rail cell carries
  the request wait, sampling temperature and retry rows, the memory-capture
  opt-in, the dispatch switch on the shared preference-row anatomy, and the
  persona contract - which now names the document it edits and lives only
  here, not in General as well.
- **The complete-persona flag follows the persona's owner.** A preset that
  ships a persona owns the flag even when the workspace flag says otherwise;
  a blank preset persona is no persona, so it no longer blanks the workspace
  prompt or steals the flag.
- **Federation and the market.** The Federation pane's Work tab edits the
  three remote-task caps (steps, tokens, deadline) with the same
  refuse-not-clamp admission semantics as the file, and the extension
  market's filter now sits above the list it narrows rather than at the top
  of the pane.
## v4.1.10 (2026-11-15)

- **Reliability kernel** (issues #347-#356): a transition is real only at the
  durability level it promises, and anything that can no longer make progress
  is stopped and accounted for rather than silently abandoned.
  `hostkit::durable` gains `CommitLevel::{Accepted, Written, Durable}`, a
  streaming `commit_stream()` and `IoStage::SyncDir`, so a segment or
  manifest commit syncs the file AND the parent directory (the weaker Windows
  guarantee is documented). `hostkit::coord` gains
  `FileLock::acquire_bounded()`; every history mutation takes the cross-process
  lock before the in-process guard (one order) with a bounded budget, so a busy
  directory is a typed error instead of a stalled UI thread, and segment
  ids/temp files are collision-safe across processes.
  History carries `HistoryError` (Read, Decode, Schema, Oversized, Locked) and
  `IndexState` (Valid, Rebuilt, Unavailable); the schema version is recorded
  per segment and in the manifest; a present but malformed column names
  segment, row and column while an absent legacy column keeps its documented
  default; a manifest that disagrees with the footers is rebuilt from them and
  one that references unavailable data is reported, not shortened; `diagnose()`
  is the offline audit. The page cache is bounded by bytes as well as pages, a
  row above the inline limit is refused before anything is written, and window
  materialization is bounded with a page-walking stream.
  Store journals carry a format version and checksum; recovery never deletes
  what it cannot read and quarantines corrupt, truncated, unknown-version or
  stale journals with a counts-only report surfaced as a startup notice; a
  failed page read is a typed `PageFailure` instead of a valid-looking empty
  page. Federation gains `Open.attempt` with an idempotent `Cancel` that stops
  the exact provider producer, every source read is bounded by one absolute
  deadline and the cancellation signal, a checkpoint survives cancellation, and
  an unloadable replay store fails closed with an audited
  `reset_replay_store()` operator recovery.
  Design: `docs/reliability-kernel.md`; solution notes:
  `docs/solutions/durability/reliability-kernel.md`.

- **Launch provider refresh is atomic**: `refresh_plugin_providers` opened the
  process-global extension host and then read the contributed provider and
  preset caches in separate lock holds, so a concurrent host open (a workspace
  switch, or another test in the same process) could swap the host in between
  and cache the other host's - usually empty - surfaces. The new
  `extension::launch_surfaces` reads statuses, providers and presets in ONE
  lock hold.

- **CI**: the rust workflow caches the workspace crate artifacts (not only the
  dependencies), the release-mode extension budgets are opt-in via
  `workflow_dispatch` instead of a fat-LTO release build on every push, and the
  gold-standard gate no longer re-runs the fmt/clippy/extension suite the
  workspace gate already ran. Together these cut a warm "Test and lint" run
  from 45 minutes to roughly 10-12.

## v4.1.9 (2026-11-15)

- **Durable Record Kernel** (issues #338-#346): one durable write path for the
  whole system. `hostkit::durable` stages every commit (create dir, temp file,
  write, sync, harden, replace) behind typed errors and a `CommitGate` fault
  seam; `hostkit::coord` gives a canonical identity and a cross-process file
  lock; `load` fails closed. Memory is rebuilt on it: `FileMemory` stores
  schema-2 `MemoryRecord`s (kind, scope, provenance, confidence, lifecycle,
  relations), migrates legacy JSON-lines on read, and every handle to one
  canonical path shares one coordinated store. The fallible surface is
  `MemoryRepository` / `MemoryStore::try_*` / `Agent::try_remember`; the
  legacy infallible methods stay best-effort adapters. Recall keeps the
  fixture-pinned legacy `search` and adds hybrid `recall` (BM25 + CJK n-grams,
  scope filtering before ranking, token budget, explanations). BSH resolves
  storage identity and access scope through `MemoryScopeResolver`, captures
  knowledge at completed turns (the `memory_capture` setting), and derives
  context diagnostics from the typed `AssemblySnapshot`, never from rendered
  strings.

- **Ferris memory contract** (`docs/ferris-memory-records.md`): extensions reach
  the kernel through `ferris_sdk::memory` - schema-2 DTOs, a `MemoryRecords`
  service, `dispatch_memory_json` for out-of-process runtimes, and the
  `memory.read` / `memory.write` capabilities. BSH provides the service per
  activation (declaration- and grant-gated, bound to the session scope, revoked
  with the activation); writes are host-bound to the viewer scope and
  attributed `extension:<id>`. `com.bos.bsh.memory-tools` is the first-party
  worked example (`memory_recall` / `memory_remember` / `memory_forget`).

- **Memory pane**: a new right-panel tab (deep link `--panel memory`) over the
  same coordinated stores - list, hybrid search with score explanations, kind
  filters, history toggle, add, edit, supersede and delete, with one activity
  log reporting the kernel's typed error labels and the last capture summary.

- **Memory pane design pass**: gradient hero with the live count and actions,
  per-kind colour identity (accent bar, tinted glyph tile, kind/scope/source
  pills), readable scope labels instead of raw UUIDs, and a card stack on the
  soft page tint. Fixed the scroll layout that hid the hero at launch and a
  zero timestamp that rendered as "20772d".

- **CI and portability**: `ferris-runtime` imports the Windows `CommandExt`
  trait where it builds suspended children (the MCP and bridge runtimes), so the
  Windows lane compiles again; the Chrome tool-runner browser case skips on CI
  hosts, where the shared Linux runner's Chrome under Xvfb is load-flaky and a
  failed launch could abort the GPUI tests running beside it.

- **Extension panel**: a periodic refresh is a quiet re-read, so the card no
  longer flashes its loading row, and the input/row layout polish landed.

- **Panels and context**: the Git panel gained a launcher tile, dedicated tabs,
  workspace follow and a drill-down that survives refresh, plus a launch-crash
  fix; the change-history list respects `.gitignore` and treats a clean commit
  as a gentle notice; context injection deduplicates repeated injections.

## v4.1.8 (2026-11-12)

- **Action-first hardening** (issue #293 residuals): the last limits are closed.
  An UNCLASSIFIED turn gets a semantic second opinion from the configured model
  through `INTENT_CLASSIFIER_PROMPT` (one words-only completion, eight tokens,
  8s timeout, cached process-wide by message and model, skipped for slash
  commands). Transient provider failures are retried twice with backoff (plus
  any registered fallback provider), the classifier's usage is drained into the
  turn's usage report, and when the provider stays unavailable the deterministic
  LOCAL feature classifier routes the message (workspace/code-object references,
  statement vs question, definition guard) instead of dropping to the keyword
  gate. The engine still spends the bounded action retry when a promise replaces
  an action (an explicit explanation turn is never nudged), and a new
  `ACTION_FAILED_NOTE` retry fires when every tool call of an action turn
  failed. A failed call of a tool that DECLARES read-only side effects is retried
  once when the failure is transient; a write, process, network or spend tool is
  never replayed, and a persistent failure is refused as a completion, logged
  through `TurnOutcome`, and surfaced in the status bar by
  `AgentEvent::ActionMissed` with its call and failure counts and a one-click
  **Retry** that resends the reader's own message. The three shipped preset
  personas (PTC, Creator, Read-only) end with an `ACTION_FIRST_PERSONA` stance.
  `complete: true` is a real switch again, drawn ALWAYS in General's persona row
  and in the composer's permission menu (on/off, disabled while no persona is
  written): it sends the persona in place of the identity, workflow and
  per-tool sections, while a compact `COMPLETE_PERSONA_CONTRACT` footer keeps
  the work-first/evidence rules in the prompt. The flag is written where the
  persona lives (workspace `[agent] complete`, or the preset's own field), so a
  shipped preset can be switched without an inert workspace flag; the composer
  badge names the mode and returns to the slot composition in one click. Docs:
  `docs/bsh-prompts.md` section 9, `docs/bsh-settings-spec.md`.

- **Action-first coding turns** (issue #293): the workflow contract now
  separates the requested deliverable from the method that produces it - a
  repository-specific "why does X fail?" gathers evidence with tools before it
  explains - and carries an explicit route for diagnose, fix/implement, review
  and explain/teach, with the first move for concrete coding work being a tool
  call rather than a narration. The runtime enforces the contract: BSH
  classifies each turn's ask (`crates/bsh/src/intent.rs`, bilingual, lexical,
  leading 400 characters) into action/explanation/unknown, the engine reads it
  from `LlmRequest::intent` and spends ONE corrective retry (`ACTION_NOTE`)
  when an action turn is answered with prose and no tool ran - skipped when no
  acting tool is available or the reply asks the reader a question, and never
  applied to explanation turns. Each turn closes with
  `TelemetryEvent::TurnOutcome` (intent, tools available, tool calls, first
  tool step, requests, whether the retry was spent, answer bytes) and a
  `turn outcome:` log line. A `complete: true` persona now logs a warning and
  publishes `persona_complete`/`workflow_contract` on `instruction.build`,
  so a talk-only turn caused by the configuration is identifiable. Behaviour is
  covered by scripted-provider tests for the blocking and streaming paths,
  including the negative cases (explanation turns, no tools, a question reply,
  one-retry bound). Documented in `docs/bsh-prompts.md` sections 4 and 9.

- **Bounded initial tool schemas** (issue #292): the tool array a request
  starts with is now accounted under one explicit per-turn budget instead of
  being assembled separately from the `find_tool` discovery budget. A new
  `react::tool::admission` module admits definitions by a policy - a
  cumulative byte ceiling, a per-tool ceiling, a reserve held back for
  discovery, and names that must never be withheld - and the engine prices the
  admitted array (`SchemaBudget::account_initial`) before each turn, so the
  initial definitions and every later reveal spend the same 64 KiB. A definition
  over budget is withheld, never dropped: it stays registered and callable, the
  search is admitted and priced in its place, and the same decision is written
  into the catalogue `find_tool` reads. `Agent::require_tool` names the
  definitions that must stay (BSH marks every tool its prompt guidance names),
  `Agent::tool_admission` reports what was withheld with bytes and reason, and
  admission is deterministic and name-sorted so the cached prompt prefix is
  stable. Requests now report their composition per step: system prompt, tool
  definitions (count and largest), skill catalogue, history and input bytes,
  plus the turn's schema spend, through `TelemetryEvent::RequestComposition`
  and the `build tools=... schema_budget=...` line. Documented in
  `docs/bsh-prompts.md`.

## v4.1.6 (2026-11-11)

- **sed tool**: the files bundle now carries a first-class `sed` tool built on
  uutils sed 0.3.0 (the `sed` crate). One program processes a private copy of a
  workspace file and replaces the file by rename only when the bytes change, so
  a failed or no-op script leaves the original untouched and the engine's output
  never reaches the GUI process's stdout; `dry_run` returns that copy's text
  instead of replacing anything. Output follows GNU's in-place semantics: `p`,
  `P`, `=`, `l`, `F` and `s///p` write to the edited file, `quiet` mirrors `-n`
  (so `quiet` plus `/pattern/p` filters the file), `line_length` mirrors `-l`,
  `backup_suffix` mirrors `-iSUFFIX`, and the result's `exit_code` is the status
  `q`/`Q` set; `F` names the target rather than the private copy. The result
  carries a bounded line diff, so the transcript's changed-files card and Diff
  pane preview a sed step's real changed lines instead of omitting it. The
  engine's compile-time sandbox is always on, refusing `e`, `r`, `R`, `w` and
  `W`. The tool honors the workspace ignore file, the permission matrix and the
  per-file lock, declares `fs.write:workspace` capability metadata, and records
  its edit in Intelligent Review.

- **Unified intelligence runtimes**: goals now carry a durable identity and
  revision that fence late round settlements, refuse overlength objectives
  instead of truncating them, and localize the round-limit blocker while keeping
  its stable code. Skills gain validated metadata (version, tags, dependencies,
  conflicts, provenance, digest), a metadata-only catalogue with hybrid
  retrieval and deterministic dependency resolution, trust policy, a task-scoped
  runtime with context budgets, and governed federated metadata merge. Tool
  discovery gains category/tag/intent metadata, metadata-aware ranking and a
  cumulative per-turn schema budget that reports what it refused. The production
  `load_skill` path now runs through the task-scoped runtime
  (dependency-first activation, trust and budget checks, digest-refused stale
  manifests, composed instructions injected as one request-scoped block and
  cleared when the task ends), discovery reports capability id/version/provider,
  and both retrieval corpora assert P@3/R@3/MRR. Added an offline
  with/without-skill activation benchmark, governed federated metadata
  discovery (policy-scoped peers, withdrawal, trust-gated remote loads), and
  turn-correlated discovery/selection telemetry with an effectiveness
  accumulator.

- **Binding parity for live runtime updates**: Python and JavaScript can now
  add/remove tools and skills while a turn is running through the shared live
  overlay (`add_live_tool`/`addLiveTool`, `add_live_skill`/`addLiveSkill` and
  their directory/removal counterparts). `list_tools` and the new
  `tool_definitions`/`toolDefinitions` include live and MCP tools, and skill
  snapshots now carry version and tags.
- **Model-written compaction**: `Agent.compact_now`/`compactNow` exposes the
  model checkpoint path alongside the existing mechanical session compaction.
- **Full plugin lifecycle**: `on_stream_token`, `on_turn_start` and
  `on_turn_end` are available in both bindings; Python plugins that omit a
  handler no longer veto that hook.
- **MCP prompts and health**: `get_prompt`/`getPrompt`,
  `get_capabilities`/`getCapabilities`, plus `restart` and `health_status` on
  the JavaScript client.
- **Tool capability metadata**: `ToolDef` carries `version`, `risk`,
  `side_effects`, `permissions`, `timeout_ms` and `max_output_bytes`, and the
  full tool definitions report them.

## v4.1.3 (2026-11-11)

- **Declarative extension panels**: a `panel` contribution ships
  `panels/<id>.json` - title, location, default visibility, a light and a dark
  theme, a refresh interval, and a view tree the host renders. The document is
  validated at load with explicit ceilings (1000 nodes, depth 32, 16 KiB per
  text leaf, 256 KiB of text, 500 table rows, 2048 characters per cell, 1 MiB
  serialized), and a component the host cannot honour is a load error rather
  than a silent fallback. The extension pane mounts these documents in the
  right-hand pane.
- **Wasm-component extensions**: a `wasm-component` guest now gets WASI preview
  2's clock and random interfaces, so `std::time` and `getrandom` work without
  a host bridge; stdout and stderr are inherited, while the filesystem,
  environment, sockets and stdin stay behind the `bsh:extension/host` imports
  and their capability checks. A wasm component can also observe hooks, which
  the extism runtime already could, under the same `hooks.observe` capability.
- **Hook points are explicit**: the host dispatches eight of them -
  `model.request`, `model.response`, `tool.before`, `tool.after`,
  `http.exchange`, `turn.start`, `turn.end` and `skill.load` - and a manifest
  naming anything else is rejected as "not a hook point this host dispatches"
  instead of silently never firing.
- **An abandoned stream still reports its exchange**: a response body the caller
  drops now reports through a drop guard that fires exactly once, so the view
  behind the vendor tap shows a truncated stream as truncated instead of
  showing nothing.
- **Right-pane deep links**: `bsh --panel=<files|terminal|diff|browser|extensions|federation|tasks>`
  opens that pane on launch, and `--browser=<url>` opens the Browser pane on a
  URL.

## v4.1.2 (2026-11-10)

- **Linux ships one AppImage**: the `.deb`, `.rpm` and portable tarball are
  gone, replaced by `bsh-<version>-linux-<arch>.AppImage`. The deb could not be
  installed on Ubuntu 24.04 at all: its `Depends` came from the release
  binary's full `ldd` closure, which included WebKitGTK's transitive
  `libicu70`/`libunistring2` because the package was built on 22.04, and apt on
  24.04 has neither. Packaging the app instead of declaring its dependencies
  removes that whole class of failure.
- **What the image carries, and why not WebKit**: bsh plus the libraries the
  host's own WebKitGTK does not already load, computed at package time from
  `ldd` - so the set maintains itself. WebKitGTK is a host prerequisite on
  purpose: it resolves its helper processes and injected bundle at paths
  compiled into the library, which no environment variable relocates, so a
  bundled copy cannot be found without a mount namespace over `/usr`.
- **Readable start-up failures**: `AppRun` checks glibc and every unresolved
  library before the exec, and prints the one command the detected distribution
  needs (`apt`, `dnf`, `pacman`, `zypper`) instead of a loader error. FUSE 2
  is optional via `--appimage-extract-and-run`.
- **Desktop integration without a package manager**: `--integrate` writes a
  menu entry pointing at the image where it sits and `--uninstall` removes it,
  compensating for the deleted deb's `.desktop` file and uninstall path.
- **Verified on clean systems**: the release job runs the image in
  `ubuntu:22.04`, `ubuntu:24.04`, `debian:12` and `fedora:41` containers with
  WebKitGTK installed, and in one without it to prove the preflight fires.

## v4.1.1 (2026-11-10)

- **Tool and skill discovery in the prompt**: the system prompt now opens with
  a discovery section derived from the request's own tool array. Its heading
  names `find_tool` and/or `find_skill` only when the request carries them, so
  a withheld tool family is never hidden and a search the request does not carry
  is never promised. The section still leads the prompt, and a build that
  withholds nothing says nothing about a search it does not have.
- **Workspace ignore file**: `.bsh/.ignore` (gitignore syntax) is honoured by
  every file tool - `list_dir`, `read_file`, `read_files`, `write_file`,
  `edit_file`, `apply_patch`, `glob` and `grep` - with the harness's own
  `.bsh` and `.bos` trees always excluded. A fresh workspace gets the file with
  every rule commented out, so nothing changes until its reader uncomments a
  line; an existing file is never overwritten.
- **File preview**: a Markdown tab opens on its rendered document with a
  Source/Preview switch, an image tab adds a `W x H - size` caption, and SVG is
  rasterized instead of painted as a tinted mask. The source buffer remains the
  editable truth for save, undo and comments.
- **Extensions pane**: tools, skills and installed extensions are searchable
  from the pane, and a declarative extension panel picks which installed
  extension it mounts.
- **Transcript scrolling**: a long, scrolled transcript keeps only its visible
  rows built and bounded instead of laying out the whole history.

## v4.1.0 (2026-11-09)

- **Intelligent Review (MVP)**: file tools now capture exact before/after
  snapshots into a content-addressed store under .bsh/review; text and
  tree-sitter structural diffs are derived from those snapshots, a new Review
  tab renders changes, findings, verification placeholders, tool provenance and
  digest-bound decisions, task attempts plus the Audit tab link to the captured
  changeset, and Audit shows every review decision across changesets as a
  timeline. Any changed file can open the full Diff pane (split/unified,
  syntax, wrapping) from its snapshots, structural rows keep their parent
  indentation, and findings open the change they name. Binary changes report
  byte counts, and images also report their dimensions. Shell output remains
  explicitly unattributed, verification evidence has no producer yet, and
  PDF/document/archive support is metadata-level in this cut.
- **Pane fit**: the Trajectory, Audit and Review tabs now fit the centre column
  at any width. Their side columns take a share of a narrowed pane instead of
  holding their designed 220/330/380/390, the step and event detail cards float
  over the body (keeping their own close) when the body would fall under a
  readable width, and the run header, filter rows and decision buttons truncate
  or wrap instead of painting past the pane's edge. An expanded right panel used
  to squeeze the run timeline to 44px, clip the session line under the header
  buttons, and put Audit's export control outside the pane.
- **Trajectory liveness**: a step now reads 进行中 only while it is still
  producing data. A tool call whose result has landed is 已完成 even while the
  rest of its turn streams, the model-inference row hands off to a call in
  flight, and a historical run no longer reports running because its session is
  still streaming.

## v4.0.3 (2026-11-09)

- **BSH interface refresh**: the settings shell now uses the macOS-style
  blue-white design system across Account, General, Models, Web Search,
  Extensions and Agent Presets, with a fixed navigation rail, runtime status,
  recent activity and the unified account/data paths.
- **Chat and trajectory**: conversation rows, composer and message actions use
  the new visual language. Trajectory gained a run navigator, step timeline,
  progress header, step inspector and rich Markdown/code/diff/image previews.
  The measured timeline remains available from the same tab.
- **Audit**: a flat event table with overview statistics, event/result/time
  filters, inline event inspector and a direct jump to the related Run.
- **Tasks**: the right dock now draws the execution tree as real work units
  with Main Agent, Subagent, Peer and Task nodes, distinct run states, a
  selected-unit inspector, a work-unit List and the durable task board.
- **Tool discovery**: the model-facing `call_tool` dispatcher was removed.
  `find_tool` now returns each tool's name, description and full JSON Schema,
  and those definitions are added to the next model step so discovered tools
  are called directly by name.
- **Federation and runtime**: additional federation work, extension runtime
  fixes, scheduling and agent-loop corrections, and test coverage for deferred
  tools and the new BSH surfaces.

## v4.0.2 (2026-11-05)

- **Ferris SDK bindings**: `nbos` and `jsbos` expose `FerrisManifest`,
  `FerrisHarness` and `FerrisHost`. A Python or JavaScript object can
  implement the Ferris SDK `Extension` interface (manifest +
  start/invoke/shutdown callbacks) and run in process through the Rust
  `ExtensionRuntime`. `FerrisHost` adds the full package host: install, list,
  versions, enable/disable, rollback, quarantine, dependency-ordered plan,
  activation of the declarative/process/MCP/Cordis/Extism/WASM runtimes,
  contribution collection, invocation, policy grants and audit. The host also
  accepts contribution/revocation callbacks, exposes event subscription and
  publication, and can register an in-process language extension as a linked
  package. A chainable `FerrisManifestBuilder` covers the full schema-2.0
  builder. The host is enabled by default through the `ferris-host` Cargo
  feature; build with `--no-default-features` for the authoring-only addon.
  Hardened after review: unknown grant scopes are refused instead of silently
  becoming `any`, contribution leases are token-scoped so a stale lease cannot
  delete a replacement's entry, a rejected contribution callback leaves no
  phantom entry, replacing a linked extension tears the old runtime down, and
  event subscription ids are no longer truncated. `registerAgentTools` /
  `register_agent_tools` registers applied tool contributions on an agent, and
  MCP/Cordis runtime coverage was added. Host assembly now lives in the shared
  `ferris-bindings` crate so Python and JavaScript cannot drift. See
  `docs/ferris-bindings.md`.
- **Python/JS bindings**: catch up with the agent-runtime surface that landed
  with builtin tools 2.0. Both bindings now expose the working plan
  (`planItems`/`setPlan`/`clearPlan`/`addPlanTool`), durable goals
  (`Goal`, `GoalStore`, goal tools), mid-turn steering, deferred tools
  (`deferTool`/`deferToolPrefix`), live prompt sections, inline skills, and
  background jobs (`JobRegistry`, job tools, job-aware bash). Agent config
  gains `personaComplete`, `compactionInputTokens`, `toolOutputCap`,
  `parallelToolCalls`, `webSearch`, `contextBudget`, `skillCatalogue` and
  `fallbacks`.
- **Python bindings**: a run now writes its state back to the stored agent, so
  conversation history survives across calls and steering reaches the running
  turn. Inline skills declared with `skill(name, content)` are registered
  instead of silently ignored, and `with_bash` works (the config object
  accepts dynamic attributes).
- **Templates**: both bindings expose `renderTemplate`/`render_template`,
  `withMemory`/`with_memory` and `estimateTokens`/`estimate_tokens` from
  `react::template` and the agent context estimator.

- **Windows**: the bridge resolves `node.exe` on `PATH`, so the Cordis runtime
  and its end-to-end coverage run on Windows CI; the Cordis entry tests that
  still hit the drive-letter path bug are skipped there with that reason.
- **Release automation**: every pipeline releases only from a `vX.Y.Z` tag
  whose version matches Cargo, jsbos, nbos and the Python `__version__`, and
  skips when it does not; the macOS dmg is built through an explicitly sized
  image, linux-arm64 builds with thin LTO so it fits a free arm64 runner, and
  a dispatch publishes with the gh CLI instead of retagging.

## v4.0.1 (2026-11-04)

**Breaking**: extension manifest 2.0 is now the only schema the host accepts, so
1.x packages must be migrated with `bsh ext migrate`. That break is why the
platform moves to 4.x.

- **Extensions**: a host-neutral `ExtensionManager` now owns install,
  activation, rollback, retry and quarantine; packages load through the
  manifest 2.0 envelope with legacy migration; `bsh ext plan` previews the
  activation plan; versioned service contracts resolve into the activation
  graph with generation-scoped leases, drain handles and fiber-owned
  revocation.
- **Ferris SDK**: the standalone `bos-ext` crates (core, runtime, SDK, smoke)
  land with a manifest surface, an author API and examples; BSH runs on the
  SDK host facade.
- **Windows**: Process and MCP children launch in an AppContainer and their
  memory is capped with Job Objects; a Windows lane covers the extension
  runtimes.
- **Agent tools**: `find_tool`/`find_skill` expose full schemas, tool-call
  errors are schema-aware, batched file reads are bounded, and a multi-file
  patch tool applies atomically; tool arguments are enforced against their
  JSON schemas.
- **BSH workspace**: installed extensions can be searched and uninstalled,
  installed themes render as cards, extension commands appear in the slash
  menu, and image paste is fixed.
- **Runtime safety**: rkyv archives arriving over the network are validated,
  session ids stay out of logs, MCP discovery and writes are bounded and run
  off executor workers, WASM/Extism cancellation interrupts pure compute,
  child process groups are terminated, and per-id lifecycle work is serialized
  so failed reloads stay retryable.
- **Release**: a tagged pipeline builds and publishes installers for macOS
  (dmg/app zip), Linux (deb/rpm/tar.gz) and Windows (msi/zip), with signing and
  notarization hooks, a tagged-tree test gate and artifact verification.

## v3.0.2 (2026-10-07)

- **Fix**: rate-limiter and retry waits are now recorded on the live
  LLM path — `rate_limit_waits`, `total_rate_limit_wait` and
  `total_resilience_time` no longer stay at zero in production runs
- **Fix**: `react()`/`stream()` record per-run token, tool-call and
  tool-time deltas instead of engine-lifetime cumulative totals; the
  `total_tokens` hook reports the run's real token sum and
  `last_stream_*` values reset at the start of each stream
- **Fix**: jsbos publish workflow serializes concurrent publishes,
  refuses mismatched tags, repairs a stranded `latest` dist-tag, and
  stays idempotent for the root and per-platform packages
- **Docs**: root, nbos and jsbos READMEs refreshed for the 3.0.2
  baseline release

## v3.0.1 (2026-10-07)

- **Memory**: in-memory and file-backed memory store with metadata
  filters and a capacity cap; `Agent::remember`/`recall`/`forget`
  ergonomics; a `{{memory}}` placeholder places recalled context in
  the system prompt
- **Templates**: `react::template` renders `{{name}}` prompt
  placeholders with typed errors
- **Bindings**: Python and JS gain a `Memory` class (shared ranking
  fixture, JSON-lines persistence) and recall-on-run
- **Tools**: `AsyncFunctionTool::from_fn` for async closures that
  own their arguments
- **Resilience**: retry classification by error type
  (`LlmError::is_retryable`, `execute_with`); the rate limiter now
  honours `retry_backoff` and `auto_wait`
- **Observability**: per-call minimum/maximum LLM wall time in
  metrics, surfaced by both bindings
- **Cleanup**: removed dead collectors and unused module code

## v2.3.7 (2026-07-13)

- **Fix**: MCP tool namespaces now use `_` separator instead of `/` to comply with OpenAI function naming restrictions (only `[a-zA-Z0-9_-]` allowed)

## v2.1.1 (2026-05-13)

- **Discoverability**: Rewrote README with problem-first hook, badge row, "Why BOS?" comparison table, hero image
- **Discoverability**: GitHub Discussions enabled, topics updated (8 tags added)
- **Discoverability**: Wiki published (12 pages — Python, JS, Rust guides, architecture, config, MCP, skills, API ref)
- **Discoverability**: PyPI metadata updated (keywords, author, classifiers, project URLs)
- **Discoverability**: npm keywords updated (agent-framework, multi-agent, llm, mcp, brainos, tools, skills)
- **Feature**: Custom OG social card image for GitHub sharing
- **Release**: v2.1.0 release notes published

## v2.1.0 (2026-05-10)

- **Python rename**: `pybos` → `nbos` published on PyPI (`pip install nbos`)
- **Python**: Resilience config API (circuit breaker + rate limiter)
- **JS**: Hooks, plugins, session management in fluent BrainOS API
- **JS**: Performance metrics (`getPerfMetrics()` / `resetPerfMetrics()`)
- **JS**: Enhanced MCP client (`listPrompts()`, `listResources()`, `readResource()`)
- **JS**: TypeScript definitions expanded
- **Docs**: Updated user guides and API references for all languages
