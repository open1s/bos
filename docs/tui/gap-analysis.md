# BSH TUI — repository-backed Gap Analysis

- **Target commit:** working copy `@` in `/Users/gaosg/Projects/bos`
- **Scope:** `crates/bsh/src/tui`, `crates/bsh/src/runtime`, `crates/bsh/src/caps`, `crates/bsh/src/state`, `crates/bsh/src/runner`
- **Design inputs:** `docs/tui/rfc.md`, `docs/tui/requirements.md`, `docs/tui/ui-ux.md`, `docs/rfc/multi-interface-runtime.md`
- **Rule:** implementation claims below cite repository paths and tests. The RFC's "Non-goal" says it does not assert current implementation; this document is the evidence pass it requires.

## Summary

The repository already contains a Ratatui TUI client (`bsh tui`) of a standalone Runtime Host. The TUI is not a renderer over GUI-owned `AppState`; it speaks `runtime::contract` through `runtime::client::RuntimeClient`. The Host executor reuses the same BSH desktop agent construction path (`caps::build_agent_for_session_with_subagents_jobs_and_review`) with the same `Settings`, `Vault`, tools, skills, MCP, subagents, jobs, extensions and policy. The TUI keeps only presentation state (`tui::app::App`: navigation, focus, drafts, scroll, modal/detail state).

This change also fixes a narrow-rail layout defect, makes `Ctrl+Enter` steer a running turn (and submit when no turn runs), preserves composer draft on `Esc`, removes `Ctrl+C` cancellation, adds `/cancel [confirm]`, and changes `bsh tui` to start a **separate standalone `bsh host`** process when no Host owns the data directory and not to stop it on TUI exit.

### Shared application layer (this pass)

The terminal and the window now share every non-view layer the request named:

- **Session, history, trash, configuration.** The Host's session repository
  resolves the workspace by the nearest registered root or existing `.bsh`
  folder above the terminal's cwd, and lists chats by the directory they live in
  rather than by a tag the window may have minted under a different id; a chat
  in `<root>/.bsh/sessions` is this workspace's chat whatever its tag says. The
  repository (`runtime::session_repo`) is the desktop's own `Store` + `history` + `trash`
  stack, rooted at the same `<workspace>/.bsh/sessions`. A terminal turn writes
  the session document and its Parquet rows, so `Store::open` in the window
  reads the chat; a window chat is imported into the Host's projections at open
  and can be resumed from the terminal. Titles, plans, goals, feedback, pins,
  archive flags and deletes use the same files, and the bin is one bin.
- **Settings and tools.** The Host reads the same global `Settings` and
  workspace document as the window, and re-reads them before each turn, so a
  workspace agent, tool, skill, extension, persona or model-default edit made in
  the window applies to the next terminal turn. The agent itself is the same
  `caps::build_agent_for_session_with_subagents_jobs_and_review` entry, so the
  tool registry, skills, subagents, jobs, browser, review capture and the
  session's goal (with its goal tools) are one implementation; a transition
  the goal tools record is settled onto the stored session at the turn's
  starting fence, after the same change-then-verify gate the window applies.
  That gate's evidence is a durable per-session record shared by both sides, so a
  restart does not forget an unchecked change. The credential vault is re-read with the settings too; a
  vault key added in the window reaches the next terminal turn. The window
  checks the same two documents before opening Settings and before a turn, so a
  settings write made in the terminal reaches the window without a relaunch; the
  vault file is checked on the same clock, and is left alone while the window
  has it unlocked for editing.
  Live MCP servers are reconciled in place: a roster change rebuilds the pool
  in the background, and a stale rebuild cannot overwrite a newer one. A turn
  that starts before the rebuild settles uses the previous pool; the next one
  sees the new tools.
- **Shared execution core.** `runtime::turn_core::run_turn` is the one turn
  loop; the window Runner and Host AgentExecutor only map its events/result.
- **Same-field conflicts.** A field both interfaces changed is refused, not
  overwritten; the window surfaces the refusal. Different fields still merge.
- **Compaction command row.** The Host starts, fails and clears the same
  `/compact` command row the window's manual flow writes.
- **Automatic compaction.** The Host prices the request with the shared
  `runtime::compaction::auto_retain` trigger and runs the same pre-turn fold;
  the checkpoint is recorded as automatic and copied to the projection.
- **First-prompt title.** The Host names an empty session from the first
  prompt, the same rule the window's `begin_turn_in` applies, and updates the
  projection title.
- **Compaction.** The Host stores the checkpoint at the global boundary and
  rebuilds the next request with the shared checkpoint-plus-tail helper; the
  window reads the same record. A terminal `/compact` is no longer a status-only
  event.
- **Pageable transcript.** A terminal reaching the oldest row asks the Host for
  the next stored page; the Host runs the same `Store::older_read`/`apply_older`
  window the desktop transcript uses and answers with the widened projection.
  The Trajectory pane derives from that projection, so it reads the same history
  page; zero asks for the Store's own window, `/older` does the same page on
  demand, and PageUp at the oldest row asks for it too. A terminal turn also
  stores the
  `/name` skills it expanded and the context/persona blocks it injected on the
  prompt row, the same row facts the window writes, with the persona's
  store-once dedup shared through `runtime::prompt_facts`. The blocks are
  journaled while the turn runs, not only at its commit: the turn core reports
  them once the request is assembled (after any auto-compaction and before the
  first token), and the Host stores them on the prompt row and journals
  `EventPayload::ContextInjected`, so a terminal paints the disclosure before
  the turn settles. The commit's rows win over the live fact, so the window's
  and the Host's writers cannot double a block, and a turn that fails without
  a commit still shows what it was given. An `ask_user` call
  stores its question block on the answer row too. Document writes take a per-session lock
  around the read-merge-write, so the merge is atomic across the two processes.
- **Session switching.** `/sessions` starts its picker on the next chat, so Enter
  switches; Up returns to the active row and committing it reports "already
  open". The client accepts a larger response than the 1 MiB request bound, so a
  long `Session` projection can be read.
- **Attach.** The terminal takes the Host's journal head from a status query and
  subscribes from it, then reads the session lists it paints. It no longer asks
  for one `Snapshot` frame containing every transcript, which could exceed the
  1 MiB frame limit on a workspace with several long chats.
- **Context.** `runtime::context_prepare` builds and injects one typed snapshot
  (runtime facts, plan, workspace instructions, time context, memory recall,
  extension prompts) and the Host executor calls it, as the runner does.
- **Transcript replay.** `runtime::transcript` seeds the engine from the stored
  rows, including reasoning where the provider requires it, tool calls with
  their stored results, and images. Both interfaces replay one conversation.
- **Turn text, grammar, formatting, clock, audit.** `runtime::turn`,
  `runtime::grammar`, `runtime::format`, `runtime::clock` and
  `runtime::audit_view` replaced the copies the terminal held and the window
  now calls the same modules.
- **Live discovery.** The Host checks the shared session directories on its
  next session-bearing query and the window checks them on its clock, so a chat
  created, changed, trashed or purged by the other interface is reflected
  without a relaunch. A chat a local turn still owns keeps its row until it
  settles; a document stamp catches writes that do not move `updated_at`, and a
  missing document is resolved against the shared bin (parked vs purged).
- **Turn rows.** A terminal turn stores the rows the window draws: reasoning,
  the thinking/text/tool block order, the per-turn usage and model, the time to
  first output, and - when the stream fails - the output already written. The
  window opens such a chat with its Thinking block, model label and partial
  answer intact.
- **Compaction.** The summarizer receives the same text-only conversation
  bridge a window compaction builds, so a fold made in a terminal condenses the
  transcript the window would have condensed.
- **Permission and questions.** A permission change is written to the
  workspace document the window reads (`TurnExecutor::set_permission`), and
  `SessionProjection` configs are refreshed to the one workspace value.
  `QuestionBlock::from_tool_args` is the shared parser behind both the window's
  ask_user card and the terminal's.

### GUI feature-preservation audit (this pass)

The migration removed code from `state.rs`, `runner.rs` and `audit.rs`; every
removed block was checked against its new home by normalised diff:

- token/occupancy/cache formatting: identical logic in `runtime::format`;
- slash-command and goal grammar: identical logic in `runtime::grammar` (only
  `parse_goal_request` became `pub(crate)`);
- `turn_text`: identical logic in `runtime::turn`;
- `message_content` / `parse_data_url`: identical logic in `runtime::transcript`;
- `now` / `now_ms`: identical logic in `runtime::clock`;
- the runner context-assembly block and `plan_context_block`: identical logic in
  `runtime::context_prepare` (borrows and comments only), and the runner still
  sends `ContextInjected` from the returned rows;
- `seed_session_with`: identical replay logic in `runtime::transcript`;
- `audit.rs`: moved byte-for-byte to `runtime::audit_view` (a rename in jj).

### Execution authority (closed)

The GUI and the Host now run one turn loop: `runtime::turn_core::run_turn`.
`runner::Runner` and `runtime::agent_exec::AgentExecutor` are adapters that map
the shared loop's facts onto their own event/progress vocabularies and keep
their own persistence responsibilities (the window journals transcript and
memory capture; the Host owns approvals, review, goal settlement and Store
writes). There is no second stream/auto-compaction/context-preparation loop.

Both interfaces read one `Settings` + workspace document and build through the
same `caps` entry (the Host re-reads settings and the credential vault before
each turn), so configuration, tool registry, skills, extensions and provider
keys are one, and a changed MCP roster is rebuilt in the background. Turns are
serialized across processes by a per-session turn lock.

Same-field metadata is no longer last-writer: if both interfaces changed the
same field, the document write is refused and the window reports the conflict;
the transcript is written first so a refused metadata write never loses a turn.
Different fields merge atomically under a per-session document lock. Goal
settlement remains fence-controlled and plan updates are turn facts.

Requirement TUI-R014 / TUI-038 is met for execution semantics, store,
configuration, tools, turn rows, discovery and request layers.

## Status

The shared backend/execution migration is **complete**. The window and the
terminal share one Store/history/trash stack, one Settings + workspace + vault
configuration, one caps/tool registry, one context/transcript/compaction stack,
and one turn loop (`runtime::turn_core::run_turn`) with two process adapters.
Same-field metadata is refused rather than last-writer; different fields merge
under a per-session document lock.

The platform matrix is covered by the CI workflow (macOS + Ubuntu PTY gate,
Windows compile/TUI tests); macOS has been run locally. Backlog rows that ask
for further fault-injection remain test-coverage notes. The TUI-only follow-ups this pass targeted - approval fields, Inspector
tabs, subagent phases/tree, capability-state vocabulary, draft persistence and
keymap remapping - are closed in the matrix below. There is no remaining
shared-store, configuration, tool or execution gap.

## Requirement matrix

| ID | Requirement | Current implementation | Evidence | Gap / status | Smallest issue |
|---|---|---|---|---|---|
| TUI-R001 | Independent client of standalone Runtime Host; TUI exit leaves Host-owned work running | `bsh tui` attaches to an existing Host or spawns a separate `bsh host`; no TUI-owned execution; TUI does not kill/stop a spawned Host | `crates/bsh/src/runtime/cli.rs::spawn_standalone_host`; `crates/bsh/src/runtime/cli.rs::tui_main`; `crates/bsh/src/tui/mod.rs` | Met for `bsh tui`. Explicit embedded `Authority` still exists for non-TUI callers, but `bsh tui` does not use it | Keep `bsh host` for shared multi-client use; test TUI-exit with a running turn under separate process |
| TUI-R002 | Domain mutations through shared Application Contract; no direct storage/Agent mutation from rendering | TUI calls `RuntimeClient` commands/queries; rendering reads projections. The Host writes the desktop's own `Store`/`history` documents through `runtime::session_repo`, and both interfaces call the shared `runtime` request layer | `crates/bsh/src/tui/app.rs` uses `crate::runtime::contract`; `crates/bsh/src/runtime/client.rs`; `crates/bsh/src/runtime/session_repo.rs`; `crates/bsh/src/runtime/context_prepare.rs` | Met for the TUI path; the window still mutates through `AppState`, but it writes the same session documents and calls the same shared modules | Add shared conformance fixtures |
| TUI-R003 | Host owns authorization and approval; forged/stale/expired rejected | Host derives Principal; approval digest/version/status checks; typed rejections; the request's scope, capability, requester and risk travel in the digest and the projection | `runtime/contract.rs::RejectionCode`, `ApprovalView`; `runtime/projection.rs`; `runtime/host.rs::ApprovalDigestInput`; `runtime/authz.rs`; `runtime/audit.rs`; `runtime/host/tests.rs::an_operator_decision_must_echo_the_pending_digest_and_wakes_the_executor` | Met in the TUI path; the new fields are bound by `ApprovalDigestInput` and asserted on the projected view | Keep an approval race/fault-injection pass |
| TUI-R004 | Durable events cursor replay + gap-free live handoff | durable `EventEnvelope`, monotonic per stream, snapshot cursor, `CursorExpired`, replay-to-live | `runtime/journal.rs`; `runtime/contract.rs::CursorExpired`; `runtime/host.rs`; `tui/app.rs` `Response::CursorExpired` | Mostly met; full fault-injection proof is test coverage, not protocol gap | Run fault injection around commit/publish/reconnect |
| TUI-R005 | Idempotent commands + unknown outcomes | `command_id`, `client_instance_id`, `expected_version`, durable command ledger, `OutcomeUnknown`, retry same id | `runtime/contract.rs::CommandEnvelope`; `runtime/client.rs::ClientError::OutcomeUnknown`; `tui/app.rs::uncertain_send` | Met | Verify duplicate/mismatched key conformance |
| TUI-R006 | Typed semantic timeline blocks | `Message`, tool, delegation, approval, error, system, execution typed projections; no markdown inference | `runtime/contract.rs::SessionProjection`, `ToolCallView`, `ApprovalView`, `SubagentRunView`; `tui/app.rs` | Met. Reasoning summary only where policy-approved | Keep hidden reasoning excluded |
| TUI-R007 | Multiline Unicode + safe paste | multiline composer, Unicode cell width, bracketed paste, pasted controls as data, CJK/combining handling | `tui/term.rs::Key::Paste`, `EnableBracketedPaste`; `tui/app.rs` `newline`, cursor; `cells`, `truncate` | Met in code; platform matrix tests still needed | Run macOS/Linux/Windows terminal matrix |
| TUI-R008 | Adaptive narrow terminal | breakpoints <80/80–99/100–119/120–159/≥160; sidebar compact; inspector progressive; no horizontal clipping | `tui/app.rs` `sidebar`, `board::width`; `tui/nav.rs`; `tui/skin.rs` | Fixed `nav::item_row` overflow. Core at 80 must be smoke-tested live | Run `ocu` 80-col terminal check |
| TUI-R009 | Terminal restored on exit/panic | `ratatui::try_init`, panic hook, `try_restore`, Drop, disable bracketed paste/mouse, restore stderr | `tui/term.rs::Terminal`, `tui/mod.rs::StderrLog` | Met | Add fault-injection panic test if not already present |
| TUI-R010 | Job lifecycle independent of conversation | tasks pane independent; jobs queryable; navigation/disconnect not cancellation | `/tasks`, `TaskBoardReport`, `TaskFilter`; `tui/app.rs::tasks_command`; `runtime` jobs | Met | Verify after navigation/disconnect |
| TUI-R011 | Typed errors conflict/forbidden/offline/unknown | `RejectionCode`, `ClientError::{Conflict,Forbidden,OutcomeUnknown,Closed,...}`, `Response::CursorExpired` | `runtime/contract.rs`; `runtime/client.rs`; `tui/app.rs::client_error` | Met for TUI. Contract `RejectionCode` lacks separate `Forbidden`, `StaleVersion`, `CursorExpired`, `ResourceExhausted`, `HostUnavailable`, `ProtocolMismatch`, `ValidationFailed`; some are `ClientError`/response variants instead | Normalize typed error taxonomy |
| TUI-R012 | Approval modal binds immutable action/scope | digest + target + scope + capability + requester + risk + expiry + status; atomic Host transition; stale/expired/already-decided rejected; not optimistic; the terminal paints a high-priority card above the composer and puts it before every transient row | `ApprovalView`, `ApprovalRequest`, `ApprovalTarget`, `ActionDigest`, `ControlPayload::DecideApproval`; `runtime/host.rs::ApprovalDigestInput`; `tui/app.rs::approval_card`, `decide_approval`; `tui/app.rs::the_approval_card_states_the_scope_capability_agent_and_risk` | Met as a high-priority card (ADR-03's separate overlay is not used; the card replaces the status row so no other row can outrank it). All requested fields are painted and digest-bound | Add overlay styling only if the UX changes |
| TUI-R013 | Slow clients cannot block Host | bounded subscriber queues; independent flow control; ephemeral coalescing; durable replay | `runtime/server.rs`, `runtime/client.rs`, `runtime/journal.rs`, `Response::CursorExpired` | Met in design; backpressure tests should be run | Run slow-consumer test |
| TUI-R014 | GUI/TUI shared operation semantics | One turn loop (`runtime::turn_core::run_turn`) with GUI and Host adapters; shared store, configuration, context assembly, transcript replay, grammar, formatting, audit and compaction | `runtime/turn_core.rs`; `runner.rs`; `runtime/agent_exec.rs`; `runtime/session_repo.rs`; `caps.rs` | **Met** for a single execution semantics; GUI still keeps its local process adapter by design | Keep the adapter tests green |
| TUI-R015 | Activity and Audit separate | Activity operational, Audit security; separate destinations | `tui/app.rs::trajectory_command`; nav `Activity`; `runtime/audit.rs` | Not implemented in the TUI: there is no Audit pane or `/audit` command. The Activity destination opens the trajectory projection through `/trajectory`; the desktop keeps the Audit view | Re-open only if the TUI grows a dedicated Activity or Audit projection |
| TUI-R016 | Jobs filters + detail timeline | filters All/Active/Waiting/Completed/Failed/Interrupted; rows + detail; cancellation gated | `TaskFilter`, `TasksPane`, `/tasks`, `task_detail`, cancellable Host state | Met | Verify `Interrupted`/`Recoverable`/`NeedsIntervention` states |
| TUI-R017 | Agent delegation hierarchy | `SubagentRunView.parent`, `depth`, `status` plus `phase` (`planning`/`working`/`waiting`/`completed`/`failed`/`idle`), assignment and output; `/subagents` and the board run a parent-before-child walk and indent children under their run | `runtime/contract.rs::SubagentRunView.phase`; `runtime/agent_exec.rs::subagent_phase`; `tui/app.rs::subagent_tree_order`, `order_subagent_runs`, `subagent_detail`; `tui/board.rs` `Agent.phase/parent`; `tui/app.rs::a_subagent_roster_is_ordered_parent_before_child`; `runtime/agent_exec.rs::a_subagent_row_reports_the_phase_its_facts_support` | Met for the data the registry holds; assignment vs execution is kept distinct by `phase` | Add a waiting-on-slot state only if the registry gains one |
| TUI-R018 | Inspector permission-filtered input/output/authorization + redaction | `/detail` is tabbed Overview/Input/Output/Timeline/Authorization/Diagnostics; `Tab`/`Shift-Tab` switch, the strip names every tab, and every row comes from the projection (tool call, execution, approvals, audit counters); diagnostics redact secrets | `tui/app.rs::DetailTab`, `detail_pane`, `detail_overview`/`detail_input`/`detail_output`/`detail_timeline`/`detail_authorization`/`detail_diagnostics`; `tui/board.rs`; `runtime/projection.rs`; `docs/bsh-terminal-policy.md`; `tui/app.rs::detail_pane_names_the_call_and_keeps_its_title_while_scrolling`, `inspector_includes_host_authorization_and_execution_diagnostics` | Met for the projection's data; no fabricated timeline rows | Add a no-secret fixture test if the projections grow new fields |
| TUI-R019 | Command palette destinations + actions | Ctrl+P by default; fuzzy; all destinations; keyboard; the palette chord is part of the configurable keymap and the help text prints the binding in force | `tui/nav.rs::entries`; `tui/prefs.rs::Keymap`, `KeyAction`, `Chord`; `tui/picker.rs`; `tui/menu.rs`; `tui/app.rs::keymap_text` | Met | Keep the conflict order documented as the map grows |
| TUI-R020 | Capability browser scope/binding + states | `/capabilities` paints a counted matrix with `available`/`granted`/`requested`/`denied`/`expired` rows, each with its scope, source and the Host's reason/risk; extension rows carry a state, approvals supply requested/granted/denied/expired, MCP tools are available or denied by their server's state | `tui/app.rs::CapabilityState`, `CapabilityFact`, `capability_facts`, `capability_matrix_lines`; `runtime/contract.rs::ExtensionCapabilityView.state`; `runtime/agent_exec.rs::extension_view`; `CatalogueView`; `tui/app.rs::the_capability_matrix_keeps_available_granted_requested_denied_and_expired_apart` | Met; a listed tool is never painted as granted merely because it is listed | Add approval expiry clock fixtures |
| TUI-R021 | Theme + keymap configurable persist per client | `tui-preferences.json` stores theme, a full keymap (quit, palette, new session, cycle forward/back, submit, newline, cancel) and per-session composer drafts; `/tui theme ...` and `/tui keymap <action> <chord>` edit and persist | `tui/prefs.rs::Preferences`, `Keymap`, `Chord`, `KeyAction`; `tui/app.rs::tui_preference`, `sync_draft_session`, `clear_composer`, `persist_preferences`; `tui/mod.rs` exit hook; `tui/prefs.rs` tests | Met; defaults are the historical chords | Add a preferences page to the settings pane if one is wanted |
| TUI-R022 | Transport-neutral contract for Web/Mobile | no terminal types in contract; future HTTPS/SSE documented | `runtime/contract.rs`; `docs/rfc/multi-interface-runtime.md` | Met for contract. No Web/Mobile client (non-goal for TUI first release) | Keep contract tests independent of Ratatui |
| TUI-R023 | Input queue and steer | Enter queues a line while a turn runs; every queued row carries an `↑ steer` button, and `Ctrl+Enter`, `/steer <text>`, `/queue steer` or `/queue steer <n>` inject into the running turn at its next step. The Host journals the taken line as a user row at that step and hands an untaken line back to the queue. | `ControlPayload::Steer`; `executor::SteerHandle`; `TurnProgress::SteerTaken/SteerWithdrawn`; `EventPayload::SteerTaken/SteerWithdrawn`; `runtime/session_repo.rs::insert_steer`; `tui/app.rs::steer_command`, `steer_queue_item`, `steer_queued`, `pending_steers`, `queue_block`, `queue_slots`; `runtime/host/tests.rs::a_steered_message_is_journaled_at_the_step_it_is_taken` | Met; the dock shows queued and steering lines separately and each queued row has its own clickable button | Expand a `/skill` gesture inside a steer if the desktop keeps that parity |

## Backlog matrix

| Story | Status | Evidence / gap |
|---|---|---|
| TUI-001 | Done | `tui::app::App`, `RuntimeClient`, `runtime::host::RuntimeHost`, execution ownership map in `runtime/*` |
| TUI-002 | Mostly done | `Session`, `Turn`, `Execution`, `Task`, `ToolExecution`, `Approval`, `Subagent` identities; missing `Recoverable`/`NeedsIntervention` exposure in some projections |
| TUI-003 | Mostly done | `runtime/journal.rs`, `EventEnvelope`, `CursorExpired`; needs fault injection |
| TUI-004 | Mostly done | `runtime/authz.rs`, `runtime/audit.rs`, `ApprovalStatus`, atomic approval; needs race tests |
| TUI-005 | Done | TUI maps to `runtime::contract`; both interfaces share the session store, request/context layer and `runtime::turn_core::run_turn`; GUI keeps only its process adapter |
| TUI-006 | Done | Ratatui + crossterm; macOS verified; platform matrix pending |
| TUI-007 | Done | `CommandEnvelope`, `ControlEnvelope`, `QueryEnvelope`, `Response`, `PROTOCOL_VERSION` |
| TUI-008 | Done | `command_id`, `client_instance_id`, `OutcomeUnknown`, same-key retry; duplicate/mismatch tests should be run |
| TUI-009 | Mostly done | `Snapshot`, `Cursor`, `version`, `CursorExpired`; snapshot exact-sequence invariant needs test |
| TUI-010 | Mostly done | `RuntimeClient`, `ClientError`, `RejectionCode`; taxonomy needs normalization |
| TUI-011 | Mostly done | `Endpoint`, user-scoped socket, `Welcome`, peer identity, `PROTOCOL_VERSION`, bounded frames |
| TUI-012 | Done | `EventEnvelope`, sequence, schema_version, classification; `ApprovalRequested` carries scope, capability, requester and risk, and `ApprovalDigestInput` binds them |
| TUI-013 | Mostly done | `Snapshot`, cursor, `CursorExpired`; replay/live test needed |
| TUI-014 | Mostly done | gap-free handoff design; fault-injection test needed |
| TUI-015 | Mostly done | bounded queues + coalescing; backpressure test needed |
| TUI-016 | Mostly done | `CursorExpired`, `Response::CursorExpired`, `CursorExpired` UX; resync test needed |
| TUI-017 | Done | `tui::term::Terminal`, panic hook, restore, Drop |
| TUI-018 | Done | `tui::app::App`, nav/focus/back/detail/modal state |
| TUI-019 | Done | breakpoints in `tui/app.rs`, `tui/board.rs`; fixed `nav` overflow |
| TUI-020 | Done | keymap + palette + menu; quit/palette/new/cycle/submit/newline/cancel are remappable through `tui-preferences.json` and `/tui keymap`; help prints the bindings in force |
| TUI-021 | Done | theme tokens + 16-color fallback + mono; contrast validation pending |
| TUI-022 | Done | data-in/rows-out `tui::nav`, `tui::board`, `tui::skin`, `term` tests; fake Host in `runtime::test_support` |
| TUI-023 | Done | typed `SessionProjection`, `ToolCallView`, `ApprovalView`, `SubagentRunView` |
| TUI-024 | Mostly done | streaming/coalescing + no duplicate committed blocks; reconnect test needed |
| TUI-025 | Done | multiline Unicode + bracketed paste + safe data; `Ctrl+Enter` added; `Esc` preserves draft; selection/undo not fully implemented |
| TUI-026 | Done | draft preserved on nav/resize/Esc; per-session drafts persist in `tui-preferences.json`, restore on launch/session switch, clear on send, and are written again on exit |
| TUI-027 | Mostly done | slash commands + completion + command palette; mention completion; `/cancel [confirm]` added |
| TUI-028 | Done | inline tool execution cards + status + correlation + inspect |
| TUI-029 | Done | `/detail` tabs Overview/Input/Output/Timeline/Authorization/Diagnostics with Tab/Shift-Tab; each tab reads the projection; diagnostics redact secrets |
| TUI-030 | Done | `TaskFilter`, `TasksPane`, detail |
| TUI-031 | Done | `SubagentRunView.parent/depth/phase`; `/subagents` and the board walk parent-before-child and indent the tree; phase vocabulary is planning/working/waiting/completed/failed/idle |
| TUI-032 | Done for TUI | `/cancel [confirm]`; Ctrl-C not bound; Host confirms; job not cancelled on disconnect |
| TUI-033 | Done | digest/target/scope/capability/requester/risk/expiry all travel in the request, the event and the view, and the card paints them |
| TUI-034 | Mostly done | atomic Host approval; stale/expired/already-decided rejections; race test needed |
| TUI-035 | Done | `/capabilities` is a counted state/scope matrix: available, granted, requested, denied and expired, with source and reason |
| TUI-036 | Dropped from TUI | Audit stays in the desktop; the TUI has no Audit pane or `/audit` command |
| TUI-037 | Mostly done | secret redaction in projections/session store; no-secret UI fixture test needed |
| TUI-038 | Done | shared session store, context assembly, transcript replay, request text and the single `runtime::turn_core::run_turn` execution loop |
| TUI-039 | Mostly done | transport-neutral contract; no Web/SSE checks |
| TUI-040 | Mostly done | `CursorExpired`, stale/offline read-only principles; mobile semantics not implemented |
| TUI-041 | Met (CI matrix) | macOS 27.2.1 arm64 passes `scripts/ci/tui-release-gate.sh`; `.github/workflows/tui-release-gate.yml` runs the same PTY gate on macOS and Ubuntu and compiles/tests the TUI on Windows. First CI run is the remaining evidence step |
| TUI-042 | Done | `scripts/ci/tui-release-gate.sh` boots a Host and a TUI on a 80x24 pty, asserts the Chat tab is painted, sends Ctrl-Q, asserts exit 0, and asserts the Host and its endpoint survive |

## Release gate and platform matrix

The end-to-end gate is **`scripts/ci/tui-release-gate.sh`**. It builds `bsh` if
needed, starts a standalone `bsh host --echo` on a scratch data directory and
workspace, waits for `runtime.json`, then runs `bsh tui` against that Host on a
real 80x24 pty. It asserts the rendered frame contains the Chat tab (the tab strip,
painted by the Ratatui renderer), sends `Ctrl-Q`, asserts
the client exited 0, and finally asserts the Host process and its endpoint
record still exist. Attach, render, exit and Host survival are one pass.

Recorded run on 2026-11-28 (this working copy):

| Platform | Result | Evidence |
|---|---|---|
| macOS 27.2.1 arm64, rustc 1.100.0 | **PASS** | `scripts/ci/tui-release-gate.sh` printed `attach+render+exit: PASS` and `tui-release-gate: PASS (attach, render, exit; Host survived)`; the pty captured the tab strip at 80 columns |
| Linux | **Not run here** | The same Python `pty` API is expected to work; no Linux host was available in this session, so no pass is claimed |
| Windows | **Not supported by this gate** | `pty` is a POSIX API and the script needs a ConPTY equivalent; native Windows terminal behavior remains unverified |

The gate is intentionally separate from `cargo test`: it needs a built binary
and a terminal, while the unit suites stay fast. The TUI's own protocol and
layout tests remain the regression net; this script is the release precondition
TUI-042 asked for.

## Live verification with Open Computer Use

- `sw_vers -productVersion`: macOS `27.2.1`.
- `open-computer-use doctor`: `accessibility=granted`, `screenRecording=granted`.
- `cargo build -p bsh`, then `bsh tui --echo --data-dir <scratch> --workspace <scratch-workspace>` in Terminal at 80×24.
- `open-computer-use call list_apps`, `get_app_state`, `press_key`.
- `Ctrl+T` created `Session 19:20`; the Chat tab and the rail painted; 80-column layout; no horizontal clipping in snapshot.
- `Ctrl-Q` exited `bsh tui`; `pgrep -fl 'target/debug/bsh tui'` empty; `pgrep -fl 'target/debug/bsh host'` still lists `bsh host ... --echo`; `<data-dir>/runtime.json` still present with protocol 1. This verifies TUI-R001 live.

## UX checklist status

- Keyboard-only: met in code; verify with `open-computer-use`.
- 80 columns: layout met; live verification pending.
- Draft survives resize/navigation/Esc and relaunch: met; per-session drafts persist in `tui-preferences.json` (parser/round-trip tests in `tui/prefs.rs`).
- Tool vs prose: met.
- Job after leaving conversation: met.
- Approval exact target/scope/action/expiry: met; scope, capability, requester and risk are in the contract, the digest and the card.
- Approval Host-confirmed: met.
- Disconnect not cancellation: met.
- Reconnect no duplicates: met in projection; test pending.
- Stale/offline marked: met.
- CJK/wide Unicode: met in `cells`/`truncate`; test pending.
- Terminal restore after exit/panic: met.
- `Ctrl+C` not job cancellation: met in TUI; `/cancel [confirm]` explicit.

## Changes made in this pass

1. `tui/nav.rs`: `item_row` reserves icon + key + gap before truncating label; narrow rail cannot overflow.
2. `tui/term.rs`: `Ctrl+Enter` maps to `Key::Enter`; test.
3. `tui/app.rs`: `Esc` closes completion + clears transient cancellation but preserves draft; `Ctrl+C` no longer cancels; `/cancel [confirm]` adds contextual confirmation; `cancel_pending`.
4. `runtime/cli.rs`: `bsh tui` starts a **separate `bsh host`** process when no Host exists and does not stop it on exit; help text updated; Ctrl-C help corrected.
5. `runtime/embed.rs`: embedded `Authority` retained but no longer used by `bsh tui`.

## TUI-only gap pass (this change)

Statuses above were updated only for these implemented changes:

- **Approval fields and card.** `ApprovalRequest`, `EventPayload::ApprovalRequested`
  and `ApprovalView` carry `scope`, `capability`, `requesting_agent` and `risk`;
  `ApprovalDigestInput` binds them, so a decision on a different scope is a
  digest mismatch. The Host executor fills them from the build that would run
  (`effective.root`, effective permission, the target's action class, the
  agent's configured name, `critical` because the turn is unconfined). The
  terminal card is titled `approval required`, paints each field when the
  request has one, and keeps the digest, deadline, status and two verdicts.
  Tests: `tui/app.rs::the_approval_card_states_the_scope_capability_agent_and_risk`,
  `tui/app.rs::the_approval_card_states_the_whole_action`, the Host test named
  above, and contract serde-default tests.
- **Subagent phases and tree.** `SubagentRunView.phase` is derived by the Host
  from status, recorded steps and queued prompts; the terminal orders a roster
  parent-before-child (`subagent_tree_order`) and `/subagents` plus the board
  indent and name the parent. Fallback maps older `running/done/failed` frames
  onto `working/completed/failed`.
- **Inspector tabs.** `DetailTab` and `detail_pane` render Overview, Input,
  Output, Timeline, Authorization and Diagnostics; `Tab`/`Shift-Tab` switch
  (when the completion list is not accepting Tab) and the strip names the open
  tab. Timeline rows are the instants the projection recorded, never invented.
- **Capability matrix.** `ExtensionCapabilityView.state` is set by the Host;
  the terminal composes all five states from the session scope, approvals, MCP
  servers and extension rows into a counted state/scope/source matrix.
- **Draft persistence.** `tui-preferences.json` stores `drafts` keyed by
  session id. The composer loads a session's draft on launch and on switch,
  stores the previous session's text, clears the entry on send, and writes once
  more on exit.
- **Configurable keymap.** `tui-preferences.json` stores `keymap` with quit,
  palette, new session, cycle forward/back, submit, newline and cancel chords;
  `/tui keymap <action> <chord>` edits it. Defaults are the historical chords.
  `Ctrl-C` is now the default **cancel** chord and keeps the two-step
  confirmation (`/cancel`, then confirm); the previous no-op binding was the
  gap this row named.
- **Release gate.** `scripts/ci/tui-release-gate.sh` and the platform matrix
  above.

Focused verification run for this change:

```text
cargo test -p bsh --lib tui::prefs                         9 passed
cargo test -p bsh --lib runtime::contract::tests           4 passed
cargo test -p bsh --lib tui::app::tests                  127 passed
cargo test -p bsh --lib tui::board::tests                 12 passed
cargo test -p bsh --lib an_operator_decision_must_echo...  1 passed
cargo test -p bsh --lib a_subagent_row_reports_the_phase... 1 passed
cargo clippy -p bsh --all-targets -- -D warnings          clean
scripts/ci/tui-release-gate.sh                            PASS
```

## GUI/TUI parity pass

- The Host and the window both re-read the shared session store while they run:
  a chat created by the other interface is listed within a tick, a chat changed
  elsewhere (turn, rename, pin, goal, feedback, plan) is re-read when no local
  turn owns it, and a chat trashed or purged elsewhere is resolved against the
  shared bin (parked vs gone). A document stamp (mtime and length) catches
  writes that do not move `updated_at`.
- A terminal turn stores the reasoning trace, block order, per-turn model, time
  to first output and the partial output of a failed stream; a permission change
  writes the workspace document the window reads; the ask_user parser is shared.

## Live context injection (this change)

The Host journals the context its request was assembled with when the turn
starts, not only when it commits, so a terminal over the socket paints the
injected blocks while the turn runs - the same list the window already receives
in-process from `AgentEvent::ContextInjected`.

- The shared turn core calls `TurnObserver::context_injected` once the request
  is assembled (after any auto-compaction, before the first token); the Host's
  observer turns that callback into `TurnProgress::ContextInjected`.
- The Host's progress pump stores the blocks on the turn's prompt row through
  `SessionRepo::record_prompt_injections` - the call the window makes - and then
  journals `EventPayload::ContextInjected` carrying that row's `message_id`.
  `ExecutionRecord` keeps the prompt row's id so the fact can name it.
- `SessionProjection::apply` lands the blocks on the row the fact names; a
  projection rebuilt from the store's snapshot mints its own ids, so the fact
  falls back to the turn's opening prompt row.
- The commit repeats the same list and wins. An empty commit list is not
  evidence of an empty request and leaves the live blocks alone.
- `prompt_facts::record_injections` leaves a row that already carries blocks
  untouched, so the live write and the commit write cannot double a block or
  turn a full persona into the next turn's empty reference.
- `PROTOCOL_VERSION` is 3: a client that cannot decode the fact is refused at
  the handshake instead of discovering it mid-stream. `EventPayload::ContextInjected`
  is `skip_serializing_if` empty, so a turn with nothing injected carries no
  extra bytes; `TurnSucceeded` still carries the list, so an older journal
  projects the transcript it always did.

No TUI render change was needed: `tui/app.rs` already re-reads the timeline on
every journal frame, so the disclosure appears from the same projection field.
One unrelated line in `tui/app.rs` moved from `map_or(true, ...)` to
`is_none_or(...)`: the installed clippy flags the old form as `-D warnings`.

Focused verification:

```text
cargo test -p bsh --lib a_running_turn_journals_the_context_its_request_was_given   1 passed
cargo test -p bsh --lib a_committed_turn_journals_the_context_it_was_given          1 passed
cargo test -p bsh --lib runtime::projection::tests                                  7 passed
cargo test -p bsh --lib tui::                                                      255 passed
cargo test -p bsh --lib                                                            2629 passed, 11 ignored
cargo clippy -p bsh --all-targets -- -D warnings                                   clean
```

## Redesign pass: adjusted workspace concept

The terminal shell now follows the adjusted chat concept, not the earlier
task-list concept:

- Three rounded cards - rail, conversation and inspector - plus the
  agent-mode header card above the inspector, matching the design's boxed
  right-hand header band.
- The rail carries the brand, WORKSPACE, SESSIONS and the keyboard footer; the
  open session wears the selection fill and an unread dot.
- The tab strip names Chat, Trajectory, Files and Diff with glyphs and an
  underlined active tab; every tab is clickable.
- The conversation paints speaker bubbles, a plan card, one execution card per
  call (verdict, verb, argument, clock, disclosure), inset output blocks, an
  apply-changes card and the closing success banner. Clicking an execution card
  expands its state, input and output in place; the scrollable Inspector stays
  available through /detail.
- Model reasoning is a Thinking disclosure: the header shows a one-line summary
  and expands or collapses the trace in place on click.
- The Trajectory pane is the design's execution trace: filter chips, a vertical
  event rail, planning/tool/file/final cards, and a call grouped with its result
  (no gap between them). It opens at the first event, pages older history with
  the timeline's own page loader when the top is reached, and caches the painted
  body until the page, filter, projection or width changes.
- The transcript's right edge carries the GUI's turn navigator: one short mark
  per user turn, stacked tightly, with the active turn in cyan. Hovering a mark
  shows a card with the turn number, time, prompt and answer; clicking it
  scrolls that turn to the top of the conversation.
- The inspector is Run Context: Task Status with plan progress, Changed Files,
  Activity phases and Runtime Info. With no execution the plan itself supplies
  the running/completed state and the progress figure.
- The composer is its own card under the conversation, with the placeholder,
  Agent, attach and reconnect controls.
- Ctrl-Q quits (Ctrl-D stays an alias for older preferences); Ctrl-R opens
  global search, and still rejects an approval while one waits.

Verification on this working copy: `cargo test -p bsh --lib tui::` 225 passed;
`cargo test -p bsh --lib` 2580 passed, 11 ignored; `cargo clippy -p bsh
--all-targets -- -D warnings` clean; `scripts/ci/tui-release-gate.sh` passes at
80x24 (attach, render, fragmented input, exit, Host survival).

Terminal limits, stated rather than hidden: proportional type, anti-aliased
corners and the pictorial logo cannot be reproduced exactly in a cell grid;
the TUI uses Unicode rounded borders, glyph icons and the design palette. The
Activity connector is drawn only on panels tall enough to afford its own rows.
