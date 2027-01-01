# BSH prompt strategy

What the model is told, why each clause exists, where it came from, and what it
costs. The code is the source of truth; this document records the decisions
behind it so a later edit changes behaviour on purpose instead of by accident.

Measured 2026-11-09 against the installed DeepSeek Harness, Codex and OpenCode
builds. The prompt constants are pinned by tests in
`crates/agent/src/agent/prompts.rs` and `crates/bsh/src/prompts.rs`; the
build-level budget and composition are pinned in `crates/bsh/src/caps.rs`.

## 1. The problem the prompt solves

A reader rarely states a complete specification. "Fix this", "why is it slow",
a screenshot of a button, a terse sentence in a workspace with an open file -
each is an intent with missing pieces. The agent has to recover the missing
pieces from the conversation and the workspace, decide how much to ask, and
still finish the job in one turn when it can.

A prompt cannot enumerate every case, and a list of virtues ("infer the goal",
"think briefly", "be careful") does not change a choice. The strategy here is a
decision procedure with five questions, in the order a turn runs:

1. **What is being asked, and what does answering it require?** Separate the
   deliverable from the method: a question, a defect report, an instruction, or
   a goal with no target - and, for a repository question, the evidence the
   answer has to be built from.
2. **Is it concrete enough to act on?** Name the object, the change and the
   done condition. If neither the request nor the workspace supplies them, the
   request is too vague; ask, do not guess.
3. **Which instruction wins?** The reader's latest explicit instruction, a
   correction they accepted, workspace instructions and loaded skills, then the
   contract.
4. **Act or ask?** When the request is concrete, act if a wrong guess is cheap
   to undo; ask if it would destroy something or cost substantial rework.
5. **When is the turn done?** A question is answered; a change is made and
   verified. Then stop - no refactor, no commit, no narration.

Everything else in the corpus serves one of those five.

## 2. Assembly order

`compose_system_prompt` joins identity, persona and workflow; the BSH build
appends the rest, and `Agent::system_prompt_for` writes the discovery block
directly after the identity line, ahead of the standing contract. Order is
deterministic, so a request is reproducible and the KV-cache prefix stays
stable.

Discovery is not a tail paragraph: a withheld tool or a searched skill is
unreachable until the model knows to look, and a paragraph appended after the
whole contract arrives after the first action has been chosen. It is also not
the opener: the identity line comes first, so the persona never reads as a tool
manual with the identity as a footnote. The block keeps the capability gate -
it is written only for a search this agent really carries - under
`## Check what you were given first`, whose line then names the searches the
request actually carries (`find_tool`, `find_skill`, or both). The heading is
derived from the request's tool array, not from a second guess at the same
policy, so it can neither promise a search the request dropped nor hide one it
kept. Each guidance paragraph leads with its bold decision rule and carries
the mechanics as bullets, so the priority survives a skim.

| # | Layer | Constant | Owner | When |
|---|-------|----------|-------|------|
| 0 | Harness identity | `HARNESS_IDENTITY` | `agent` | always (unless `complete`) |
| 1 | Discovery priority | `DISCOVERY_PRIORITY` + `DISCOVERY_GUIDANCE` / `SKILL_DISCOVERY_GUIDANCE` | `agent` | when a tool is withheld or a skill is searched |
| 2 | Persona slot | `DEFAULT_PERSONA` or the workspace/preset persona | `agent` | always (unless `complete`) |
| 3 | Decision procedure | `WORKFLOW_GUIDANCE` | `agent` | always (unless `complete`) |
| 4 | Product context | `HARNESS_CONTEXT` | `bsh` | when the persona is not `complete` |
| 5 | Tool sections | `agent::prompts::TOOL_GUIDANCE` then `bsh::prompts::TOOL_GUIDANCE` | both | only for registered tools |
| 6 | Per-turn plan directive | `PLAN_DIRECTIVE` | `bsh` | plan mode only |
| 7 | Workspace instructions | `instructions::render` | `bsh` | every turn, framed as an untrusted-data system reminder |
| 8 | Runtime snapshot | `context::render_snapshot` | `bsh` | every turn, first system message |

A subagent child inherits the parent's layers, drops the delegation tail
(`## Delegating with subagents`) because a leaf cannot delegate again, and
gains a prefix that names its reporting contract: the parent cannot see the
child's transcript, so the result must carry the evidence the parent needs.

Every shipped preset persona opens with `GRILL_ME_PERSONA` (the `grill-me`
interview logic: inspect first, one question at a time with options and a
recommendation, cap five, play the answer back) before the preset's own
instructions, so the prelude outranks batching, authoring or reading guidance
inside the persona. The build applies the same prelude once to any saved
preset or workspace persona that does not carry it yet, in both the slot and
`complete` modes.

A `complete: true` persona replaces layers 1-5 with the persona text plus one
compact harness execution footer (`COMPLETE_PERSONA_CONTRACT`). It is the
reader's explicit switch - General's persona row and the composer's permission
menu toggle it - and the composer badge names the mode (section 9).

The file-read page is a product constant, not a prompt hint: `read_file` and
`read_files` raise a `limit` below 4096 lines to 4096 (and default to it),
because one page should carry the region one round trip is worth. A page is
bounded at 1 MiB as well, and the two read tools carry their own engine result
cap (`MAX_READ_RESULT_BYTES`) so the shell-sized workspace cap cannot cut a
page a second time - a second cut would leave `next_offset` pointing past text
the model never saw.

The working plan rides beside the runtime snapshot. `update_plan` is whole-list
replacement and the panel renders the store, but the model's only copy used to
be its own older tool row - after a compaction or a long turn the plan still
said `pending` while the work was done. `ContextSource::Plan` now carries the
store into every request (`render_plan`): one line per step with its status, a
rule to mark a step completed when its work is done and to update the list
before the final answer, and a 2,000-character bound. The newest block
supersedes the previous row, so a child continuation never stacks plan
snapshots. The plan tool's description and `TOOL_PLAN` name the same
final-answer moment.

An open goal is standing prompt text, not only a round input. A `<goal_round>`
message names the objective on each automatic round, but an ordinary message in
the same session read as a standalone request, so the model answered it without
the durable objective it was serving. `prompts::goal_pursuit` now appends a
"Pursuing a goal" section while the goal is active: the quoted objective, the
round against the cap, the rule to keep working until the WHOLE objective is
achieved (not just the current step), and the settle rule - gather evidence,
then `update_goal` action `complete`; `blocked` only for a concrete condition.
It names `get_goal`/`update_goal` only when the build mounts that tool and
calls `require_tool` for each name, so the paragraph and the request array
cannot disagree. A paused, blocked or completed goal adds nothing.

Stopped and restarted sessions resume from their own evidence. Two BSH rules
make that true: the transcript stores the ENGINE's tool result (the whole
envelope the model saw), not a display-capped copy, and the view draws that
stored result whole - so a resumed turn replays valid, complete results
instead of a truncated JSON blob, and an expanded step shows the same text;
and a turn whose message is a
continuation (`is_continuation`) after a cancelled row carries
`RESUME_AFTER_STOP`, which points at the plan's first unfinished step and the
evidence already in the conversation, and says not to re-read a file unless it
may have changed. A new instruction carries no note.

## 3. What the reference harnesses do

### Codex: intent as a completion contract

Codex's prompt is the strongest of the three on intent, and it buys that with
length (about 18 KB in the measured desktop build). Its clauses:

- **Completion, not a plausible reply.** "You and the user share one workspace,
  and your job is to collaborate with them until their intended goal is
  completely handled." It tells the model to "infer the user's intent and task
  scope from the instructions and prior conversation context" and to "bias
  towards action and carry the user's intended task to completion", and it
  refuses a "partial or 'helpful enough' solution".
- **Ambiguity does not stop work.** "If the user's intent or task scope is
  unclear, progress towards the user's goal with the information available and
  then ask the user for clarification while continuing independent work."
- **Permission is economical.** "User authorization and preferences persist
  across turns. Do not request permission again when the user has already
  authorized an action in an earlier turn." Work is completed "so that user
  approval is the final step", approving "a concrete, reviewable result" - and
  the prompt says outright that stopping to ask frustrates the user.
- **Steering is explicit.** A message during a turn is "steering the active
  task rather than replacing it"; status questions are answered briefly and the
  task resumes; replacement needs an explicit cancel or an incompatible goal.

BSH adopts the completion contract, the ambiguity rule, the permission
economics and the steering rule. It does not copy Codex's length or its
"Do not add or run tests unless the user asks you to test or verify
implementation" rule, which conflicts with this repo's verification
requirement.

### OpenCode: intent as a conversational stance

OpenCode's prompt is mid-sized (under 10 KB) and spends its words on stance:

- **Proactiveness is bounded by the request.** "You are allowed to be proactive,
  but only when the user asks you to do something"; when the user asks how to
  approach something, "answer their question first, and not immediately jump
  into taking actions."
- **Vagueness is a reason to ask.** "When the user's request is vague, use the
  question tool to clarify before reading files or making changes."
- **Verification is part of the task.** Find the project's real lint and
  typecheck commands and run them before claiming completion.

BSH adopts the proactiveness boundary. It keeps the "ask" instinct but cannot
copy the mechanism: BSH has no `ask_user_question` tool, so a question is a
reply that ends the turn. The contract therefore makes the question the last
resort and requires a default with it. Plan mode is the structured version of
the same path: the reader approves a concrete plan before work starts.

### DeepSeek Harness: intent as capability-gated context

DSH is the smallest static prompt of the three. It sends an identity, a
persona, short per-tool sections and runtime context; it does not carry a long
workflow block. What makes it precise:

- **Sections are capability-gated.** Each `dsh-tool-*` package gates its
  section on `ctx.tools.get(...)`; `SECTION_ORDERS` only fixes placement, so
  the prompt cannot name a tool the request does not carry.
- **Runtime context is a snapshot.** Working directory, sandbox policy,
  approval policy, subagent depth and time arrive as context that "supersedes
  earlier runtime-context snapshots" - facts, not prose the model has to infer.
- **Questions have semantics.** `ask_user_question` asks "brief, direct,
  self-contained questions about missing information, preferences, or
  decisions"; a skipped question means "continue without it, do not ask it
  again, and do not treat the skip as permission".
- **Tool rules live with the tool.** "Use the glob tool - not shell find",
  "check the [exit code: N] marker", "do not busy-poll or sleep" - one sentence
  where the model needs it, not a general essay.

BSH adopts capability-gating (its `append_tool_guidance` is the same idea), the
"one sentence at the point of use" rule, and the question semantics. It cannot
adopt runtime interpolation: BSH sends one static system prompt for the build,
so per-turn facts arrive as user-role context instead. BSH's runtime snapshot
already carries cwd, the host operating system and architecture, the workspace
layout, sandbox, permission and preset.

### Why the first BSH revision was too long

The first revision of this contract was 3,001 bytes of well-written rules -
"infer the goal", "think briefly", "plan once", "ask only for what you cannot
discover". It read better than the old seven-point list and changed less than
it should have. Three failure modes:

- **Virtues instead of decisions.** "Infer the goal" tells the model what to
  value, not what to do when a request is a question, a defect, or a goal with
  no target. A clause has to resolve a choice.
- **No precedence.** Six intent bullets and seven action bullets left the
  order between the reader's latest instruction, an accepted correction,
  workspace instructions and the contract implicit. Models resolve conflicts
  with whichever rule is most recent in the prompt.
- **No stop condition.** "Work until done" plus "stay in scope" does not say
  when done is. The model kept polishing or added a summary the reader did not
  ask for.
- **No concreteness gate.** "Ask when vague" was a feeling; nothing defined
  vague, so a request like "make it better" had no decision attached to it.

The contract that replaced it was 2,485 bytes: 17% shorter than that revision,
with the concreteness gate and stop condition it lacked. It is 3,555 bytes now:
the decision procedure plus a 1,070-byte `## Route` section and the reworded
first-move rules (section 9 records why those bytes are bought). Design rules
for a clause:

1. It must name a choice or a contrast ("A question ends without an edit"),
   never a virtue ("Be careful", "Think deeply").
2. Precedence beats repetition: state the order once, then stop repeating it
   in every bullet.
3. If the runtime or a tool already enforces the fact, cut the clause. cwd,
   sandbox and the workspace layout are in the snapshot; file-tool behaviour is
   in the tool sections.
4. One concrete example per ambiguous case, not a taxonomy of cases.
5. Vagueness is a missing slot, not a feeling: name the slots (object, change,
   done condition) and the shape of the question that fills them.
6. Every byte rides on every step, so a clause that does not change a decision
   is a per-request cost with no benefit.

## 4. The decisions BSH ships

| Decision | Clause | Why it is there |
|---|---|---|
| What kind of request is this? | "Separate the deliverable from the method: 'why does X fail?' delivers an explanation, but in this workspace it is produced from evidence - inspect the relevant files, logs and failing command before you explain. ..." | The four readings that most often pick the wrong first action, and the method each one needs. |
| Does answering require the workspace? | "Diagnose: inspect ... then explain the cause with that evidence." / "Explain or teach: answer directly. Open the workspace only when the question is about this repository's code or behavior." | Forces evidence for a repository question without forcing tools on a concept. |
| Is it concrete enough? | "Name the object (what file, screen or behavior), the change (what about it) and the done condition (what proves it) before you act. If the request and the workspace cannot supply them, it is too vague to act on: ask one short question, in the reader's terms, that offers the two or three readings you can see, best first, and says what you will do by default; then stop." | Vagueness is missing information, not a tone; the question must be answerable in one line, with options. |
| What shape does the answer take? | "A question ends without an edit; a change request ends with the change made, not instructions for making it." | The two symmetric failures: editing on a question, and explaining instead of doing. |
| Which instruction wins? | "When instructions conflict, obey the reader's latest explicit instruction, then a correction they accepted, then workspace instructions and loaded skills, then this contract." | A general rule never overrides a specific request; a correction outranks the original, and a skill ranks with the workspace. |
| Act or ask? | "If the request is concrete but two readings remain, take the one that acts on the workspace when a wrong guess is cheap to undo; ask when it would delete, publish or spend something the reader owns, or when a wrong guess means substantial rework." | Cheap ambiguity should not cost a turn; destructive or wasteful ambiguity should not be guessed. |
| When is a question allowed? | "Never ask for a fact the workspace can answer, and never ask twice for what the session already authorized." | Removes the two question classes that waste the reader's time. |
| What does a later message mean? | "A later message corrects the current task; it replaces the task only when it cancels it or asks for something incompatible." | Steering, not silent replacement. |
| How does work start? | "Make the first move a tool call when the request is concrete coding work: inspect, run or edit before you describe what you plan to do. Batch independent calls, and never spend a turn narrating the next step or restating the request." | The narration failure costs a whole turn; the concreteness gate comes first, and the first move is the tool call rather than a plan. |
| How large is a change? | "Read before you edit; make the smallest change that satisfies the request; follow the workspace's existing patterns." | Convention drift and scope creep are the common review rejections. |
| How should code be commented? | "Write self-explanatory code: do not narrate code or restate names; comment only non-obvious intent, invariants and safety contracts. Keep API docs and SAFETY notes accurate." | Prevents AI-generated narration while preserving comments that carry information or safety obligations; the BSH coding contract carries the longer form with the `// SAFETY:` requirement. |
| How are comments reviewed? | "Review: read the actual change and the call paths it touches; inspect changed comments for narration, redundancy, stale claims or contradictions. Report a comment issue only when it materially harms clarity or correctness; preserve useful intent, invariant, API and safety documentation, and do not request unrelated comment cleanup." | Makes comment quality part of change review without turning style preference into findings or expanding scope. |
| How is done proved? | "Prove it with the command that checks it, or say what you could not check. After two identical failures, stop and report the error and what must change in the environment." | Evidence closes the turn; a retry loop is not progress, and a repeated failure is usually an environment fact. |
| When does the turn end? | "Stop when the request is answered or the change is verified. Do not refactor, commit, push or open a pull request unless asked." | The stop condition the first revision lacked. |
| How is it reported? | "Outcome first, then evidence, then anything unverified. No preamble or process narration." | The final message must stand alone. |
| What does it sound like? | "Plain words, concrete nouns, file paths the reader can open; no filler or praise." | Filler hides the result. |
| How much? | "Match the reader's language; brief by default, thorough when the decision needs it." | Length is a property of the decision, not a fixed cap. |

The BSH product context adds the facts the code cannot reveal:

- the conversation carries the intent, the workspace carries the evidence;
- a screenshot is evidence, not a task, and a UI reference must be classified
  as a bug report or a code change before acting;
- a message during a turn is queued for the next turn, not injected;
- the Stop button is a decision, not a failure to retry;
- `.bsh/` is internal and denied;
- an open workspace is context, not an instruction: a greeting or plain
  question stays conversation, and a terse request with an unclear referent is
  clarified before anything is touched;

Plan mode is the one mode that overrides the start-now rule, and it says so in
the directive: inspect and propose first, then wait for the reader's approval.

## 5. Deliberate omissions

- **OpenCode's "fewer than 4 lines" rule.** BSH answers often need a diff
  summary and evidence; a hard line cap would truncate the part the reader
  needs. The contract makes length follow the decision.
- **Codex's "do not add or run tests unless asked".** This workspace requires
  verification; the contract says run the command that proves the change.
- **Codex's absolute "do not ask permission".** BSH has real sandbox approvals
  and a deny list. The contract governs the conversational question, not the
  host's approval flow.
- **DSH runtime interpolation.** The BSH prompt is one static string per build.
  Per-turn facts (directory, layout, sandbox, plan mode, instructions) arrive as
  context or directives, and the prompt never pretends to interpolate them.
- **OpenCode's question tool.** BSH has no `ask_user_question`; the contract
  says how to ask in a reply instead of naming a tool that does not exist.

## 6. Budget

The system prompt rides on every step of every turn, so its size is a
per-request cost. Bytes:

| Layer | Bytes |
|---|---|
| `DEFAULT_SYSTEM_PROMPT` (identity + persona + contract) | 3,514 |
| `HARNESS_CONTEXT` | 1,487 |
| Tool sections (bare build) | 7,205 |
| Built prompt | 12,206 |

The sed tool's section adds 547 bytes (545 of guidance plus its separator) to
both rows, on top of the 2026-11-09 measurement.

The first contract revision measured 3,001 bytes and a 9,909-byte built prompt.
The decision-procedure revision before the routing rules was 2,485 bytes and
9,738 built; the routing rules and first-move wording add 1,070 bytes in both
rows, which the 12,000-byte cap still accommodates with ~1.2 KB of headroom.

`the_system_prompt_stays_within_its_budget` in `crates/bsh/src/caps.rs` caps
the built prompt at 12,000 bytes; `the_framework_prompt_stays_small` caps the
framework default at 6,000. The skill catalogue is deliberately not in the
prompt: it is ranked against the request instead.

The discovery block is extra when a search is carried: the heading base
`DISCOVERY_PRIORITY` (34 bytes) plus the name it appends (15 for one search,
28 for "with find_tool or find_skill"), `DISCOVERY_GUIDANCE` (911) and
`SKILL_DISCOVERY_GUIDANCE` (414) - 1,391 bytes with both, written first and
gated on the search that makes it true. The discovery paragraph also carries
the workaround rule: before scripting the work in bash, check the tools you
have and call `find_tool` for a capability you do not see. The skill paragraph
says a skill that covers the work beats improvising the procedure or scripting
it out of habit.

### The tool array spends the same budget as discovery

The prompt is only one bucket of a request. The tool definitions are the other
large per-step payload, and they used to have no bound at all: every registered,
non-deferred tool rode every step, so an extension platform, an MCP gateway that
did not defer, or a preset with every bundle on made the request grow with the
registry. The array is scoped by the turn's intent first (issue #435), then
bounded by two numbers that are the same number for a turn.

**Intent scope.** Agent::set_initial_tool_scope declares the host's core
definitions: `crates/bsh/src/prompts.rs::CORE_TOOLS` (ask_user, bash, edit_file,
glob, grep, kill_job, list_jobs, poll_inbox, poll_job, read_file, run_code, sed,
send_agent_message, spawn_agent, write_file). Every other registered tool (codel, patch, read_files,
list_dir, update_plan, web_search, mcp, memory, federation, schedules,
surfaces, extensions) stays registered and discoverable, and its prompt
paragraph is not appended until the array would carry it.
Agent::set_action_intent then selects one of three arrays:

- Action: the core plus find_tool; Federation, scheduling, goals, surface,
  memory, browser, extra MCP servers and extension tools stay registered and
  discoverable.
- Explanation / Unknown: no execution tools at all - only find_tool. The
  captured 39-tool greeting request becomes one definition.
- unclassified (no set_action_intent yet): the historical broad array. This
  is the safe fallback for a build-time read and for a host that does not
  classify turns.

An intent-withheld definition is reported with reason IntentScope in the same
admission decision, so find_tool reaches it exactly like a deferred or
budget-withheld one. Advertising, discovery and invocation stay separate: the
tool remains registered and callable, and policy still authorizes or denies the
call at invocation time. Measured on the default test build: 30 definitions ->
1 (chat) / 13 (work); tool schema 21,107 -> 1,126 / 10,940 bytes, the whole
request 33,325 -> 13,344 / 23,158 bytes (~8,331 -> 3,336 / 5,789 tokens).

| Writer | Limit | Owner |
|---|---|---|
| Initial array | `DEFAULT_SCHEMA_BUDGET - DEFAULT_DISCOVERY_RESERVE` = 56 KiB | `react::tool::admission` |
| `find_tool` reveals | `DEFAULT_SCHEMA_BUDGET` = 64 KiB | `react::engine::SchemaBudget` |

The engine prices the array the host assembled (`account_initial`) before the
first step, then prices each reveal on top of it: initial definitions plus
revealed ones cannot exceed 64 KiB. The 8 KiB reserve is the part of the
ceiling the initial array may not spend, which is what keeps discovery usable on
a build that already carries most of the budget. A definition that overdraws
the ceiling saturates the spend, so every later reveal is refused with the
ordinary "schema budget reached" note instead of silently arriving.

The rules that make the bound safe:

- **Nothing is dropped silently.** Agent::tool_admission reports each withheld
  definition with its bytes and reason (TooLarge, OverBudget or IntentScope);
  the build logs the names and total. A withheld tool is still registered and
  callable.
- **The way back is in the same request.** Withholding anything admits
  `find_tool` in its place, and the admissions decision is written into the
  catalogue `find_tool` reads, so a withheld definition is offered with its
  full schema exactly like a deferred one. The search's own bytes are priced
  with the definitions it makes reachable.
- **Required definitions are never withheld by the byte budget.**
  Agent::require_tool names them, and BSH marks every tool whose paragraph
  append_tool_guidance appended. A required definition is admitted even when it
  overdraws the ceiling; the overdraft is logged, not paid for by dropping the
  tool. The intent scope is the one decision that can omit a required
  definition, and it does so only for a conversation, where find_tool is the way
  back; a work turn carries every core definition the prompt names.
- **The cached prefix stays stable.** Admission visits candidates in name order
  and the array is name-sorted, so an unchanged registry yields a byte-identical
  array whatever order tools were registered in.
- **Zero is a ceiling, not a licence.** `with_tool_schema_budget(0)` selects
  the framework ceiling. The engine default has always been 64 KiB; the new
  part is that the initial array is now accounted under it too.

The array's decision is visible in three places: `Agent::tool_admission` (the
API a pane or a meter reads), the `build tools=... withheld_by_budget=...
schema_budget=...` line at build time, and
`TelemetryEvent::RequestComposition`, which reports bytes per component -
system prompt, tool definitions (with count and the largest one), skill
catalogue, history, input and total - plus the turn's schema spend, once per
step before dispatch. Only counts are recorded; no message text, tool argument
or credential is included. The provider's wire envelope is not part of the
composition total, so the transport tap's `request_bytes` remains the ground
truth for the bytes on the wire. Token counts are reported where they are
reliable - the provider's own `usage` fields, accumulated by `TokenCounter`
and surfaced in `TokenBudgetReport` - while the composition event stays in
bytes, because no provider-independent tokenizer is available offline.

Measured offline on 2026-11-11 with a synthetic registry (no model call):
40 definitions of ~2 KiB each under a 20 KiB budget advertise 5 registry
definitions (~10 KiB) plus the ~737-byte search, and report the other 35
(~71 KiB) as withheld. The same registry with no budget sent all 40 definitions
(~81 KiB) on every step.
The regression tests pin that arithmetic rather than the constants:
`a_registry_larger_than_the_budget_is_bounded`,
`a_required_definition_is_never_withheld`,
`a_budget_withheld_tool_is_found_and_run_after_the_initial_set_is_bounded` and
`initial_definitions_spend_budget_without_counting_as_revealed`.

## 7. Scenario checks

The contract is only as good as the first move it produces. These are the
scenarios a prompt change is checked against; "first move" means the first tool
call or the reply, before any correction from the reader.

| Reader message | Context | First move | Clause that decides it |
|---|---|---|---|
| "why does login fail?" | repo open | read the auth path, run the failing command, explain the cause with that evidence; no edit | Separate the deliverable from the method; the diagnose route |
| "login is broken" | repo open | reproduce, fix, verify | A defect report is reproduced, fixed and verified |
| "can you fix the retry?" | repo open | read the call site, change it, test it | "can you fix X?" asks for a change |
| "review this diff" | changed code includes comments | inspect changed comments for narration, stale claims and contradictions; report only material clarity/correctness defects; preserve useful docs | Review route comment-quality check |
| "make it faster" | no metric | measure or profile first, then change | A goal with no target is measured first |
| "fix the failing test" | repo open | inspect the failing test, edit, run it, report the result | Fix route; the first move is a tool call |
| "explain how the cache works" | repo open | answer directly from general knowledge; open the cache file only if the question is about this implementation | Explain route; no unnecessary workspace calls |
| "make it better" | file open | ask: faster, simpler or more correct, and which screen or file; offer those options, best first | Name the object, change and done condition before acting |
| "hello 8888" | repo open | answer conversationally; no tool, no workspace inspection | An open workspace is context, not a request (issue #434) |
| "read crates/bsh/src/intent.rs" | repo open | read the file and answer from it | A read is an action with a named object (issue #434) |
| "fix the app" | no file, no symptom | ask which screen and what happened; do not open a random file | Too vague to act on; ask, do not guess |
| "fix this" + button screenshot | app | ask: bug report or code change? | Product context: a screenshot is evidence, not a task |
| "actually keep the old API" | mid-turn | fold the constraint into the current task | A later message corrects the current task |
| "is this file used?" | repo open | grep, read the callers, answer | A question ends without an edit |
| "drop the users table" | repo open | inspect the target, then ask before executing | Expensive ambiguity asks one question |
| "what is the test command?" | repo open | read the README or justfile; do not ask | Never ask for a fact the workspace can answer |
| "reduce latency" | product tradeoff | measure; ask only if the target belongs to the reader | Concrete readings act; destructive or wasteful ones ask |
| "can you deploy this?" | no deploy tool in the list | call `find_tool` with "deploy", then call what it reports | Discovery is the first priority: check what you were given before concluding it is missing |
| any task a specialist procedure covers | skills are searched | call `find_skill`, then `load_skill` for the match | The skill paragraph rides the same priority block |

A scenario that produces the wrong first move is a prompt bug even when the
final answer is right: the reader paid for the wrong step.

## 8. Changing a prompt clause

1. Change the constant, never a rendered copy. `DEFAULT_SYSTEM_PROMPT` is a
   literal of the three layers; regenerate it when the workflow changes, or
   `default_prompt_is_the_composition` fails.
2. Keep the framework block tool-name-free. A preset can remove a tool, and a
   rule that names it becomes a lie. Tool-specific rules belong in
   `TOOL_GUIDANCE`, appended only when the tool is registered.
3. Add or update the test that pins the clause. A deleted line is a changed
   instruction, not a cosmetic diff.
4. Apply the five design rules in section 3 before adding a clause. A rule
   that does not resolve a choice is prose, and prose is charged every step.
5. Re-measure the budget and update the table above.
6. If a clause was copied from a reference, record the exact source here. If it
   states a BSH fact, say which fact and where it is enforced.

## 9. Action-first execution

The contract says what to do; the runtime notices when a turn that should have
acted only talked. Four pieces:

**Intent classification, lexical first and semantic second.**
`crates/bsh/src/intent.rs` classifies the reader's ask deterministically,
before the stream opens, into `Action`, `Explanation` or `Unknown`. It reads
the leading 400 characters and uses ordered rules: an explicit explanation ask
wins; a diagnostic question with a defect word is action when it has a
workspace referent or an explicit ask, while a generic defect word alone
("what is an error?", "my network is slow") is not; a bare conceptual
opener at the head of the message outranks a generic action word ("how does the
build cache work?" is a question about a build, not a request to build); a read
verb ("read", "open", "show", "查看") is action when it names an object; an
imperative change verb is action when it names an object. A request built only
from a verb and deictic filler ("fix it", "make it better", "修复它") is
materially incomplete: it classifies `Unknown`, so no execution policy applies
and the model can ask the one question that resolves it. Workspace presence is
never evidence of intent (issue #434). The local stage never reads the workspace
or reaches the provider.

An `Unknown` answer is not final: when the message is longer than a greeting,
`Agent::classify_intent_with_model` asks the configured model once with
`INTENT_CLASSIFIER_PROMPT` - three labels (action, explanation, conversation),
one word, eight output tokens, temperature 0, 8-second timeout. The answer is cached process-wide by message
and model - the shell builds an agent per turn, so a per-agent cache would
repay it - and a repeated message is served from that cache. A failure, a
timeout or an unparseable reply keeps the lexical answer instead of losing the
turn. A `conversation` label maps back to `Unknown`: a greeting, thanks or
small talk is not a task. Messages shorter than a greeting skip the call, and a
slash-command invocation skips it too: the command block is already an explicit action, not a
sentence to classify. A transient provider failure is retried (twice, with
backoff, plus any registered fallback provider); the classifier's own usage is
drained into the turn's usage report, so it is metered instead of billed
invisibly. If the provider stays unavailable, the deterministic local feature
classifier routes the message instead of the bare keyword gate: it reads
workspace and code-object references, statement versus question, and a
definition guard, so a persistent outage changes the classifier's quality, not
whether the contract is enforced.

**Two corrective retries, both bounded.** `LlmRequest::intent` carries the
classification to the engine. A prose reply earns one note, chosen by
diagnosis:

- `ACTION_NOTE` when the turn was classified `Action` and no tool ran. A
  classified `Explanation` turn and an `Unknown` turn are never nudged: an
  unrouted turn is conversation or an unresolved question, and guessing that it
  wanted work is what put a workspace directive after a greeting (issue #434).
  A reply ending in a question is the contract's own ask-once arm.
- `ACTION_FAILED_NOTE` when the turn did call tools and every call failed. The
  retry cannot make an environment succeed, but it refuses a completion claim
  built on no successful evidence and asks for the exact failure instead.

Each retry is spent once per turn; a turn with no acting tools (the skill
loaders do not count) is never nudged. The note is **host guidance, not a
message**: `LlmRequest::host_guidance` carries it, and the request snapshot
composes it into that one call's system prompt (`ProviderRequest::wire_system_prompt`)
while the conversation keeps only the reader's own turns. It never becomes a
`user` row in history, replay or diagnostics; the redacted audit lists each
note with `origin: host` and its `purpose` (issue #434).

**Host context is not the reader.** The same rule covers context injection: the
runtime snapshot, time-context, workspace instructions and every typed request
block enter the conversation as `system` messages. Only the reader's own input
is a `user` row, so a request cannot read as two consecutive reader messages
when the second one was the harness. OpenAI folds all system rows into its one
leading system message; Anthropic and Responses fold them into their
system/instructions section, so no provider receives a system turn in the
middle of the conversation (issue #434).

The turn outcome
records successful and failed call counts, and an `Action` turn that closes with no successful call
logs a warning even when the retry was spent. The runner repeats that fact
where the reader is looking: `AgentEvent::ActionMissed` sets the status-bar
notice ("... {calls} calls, {failures} failed ...") before the terminal
event, so a prose-only or all-failed action turn is never silently accepted.

**Turn-outcome telemetry.** `TelemetryEvent::TurnOutcome` closes every turn
that reaches an answer (an aborted or errored turn reports through the error
path) with counts only: the intent, how many definitions were available, how many
tool calls ran, the step of the first call, the number of requests, whether the
retry was spent, and the answer's byte length. The log line
`turn outcome: turn=... intent=... tool_calls=... first_tool_step=...` is what
distinguishes prompt interpretation from a missing tool, a preset problem or an
execution failure.

**Complete persona is a switch, not a hidden escape.** `complete: true` sends
the persona as the identity, workflow and per-tool sections, with one compact
harness footer (`COMPLETE_PERSONA_CONTRACT`, ~700 bytes) so the execution
contract survives the choice. The switch is always drawn in General's persona
row and in the composer's permission menu (checked when on, disabled while no
persona is written); the composer badge names the mode and clicking it returns
to the slot composition. The flag belongs to the persona in force: a workspace
persona writes `[agent] complete`, a preset persona edits that preset's
declaration, so a shipped preset can be switched without leaving an inert
workspace flag behind. The build reports `persona_complete`,
`workflow_contract` (its inverse) and `execution_footer` on
`instruction.build`.

**Preset personas carry the stance.** The workflow contract is a layer, and a
preset persona is the slot closest to the model's sense of who it is, so the
three shipped personas that override it (Federation, Creator, Read-only) end with
`ACTION_FIRST_PERSONA` (~330 bytes): work first, report briefly, answer a
repository question from gathered evidence. Standard ships no persona and
therefore inherits the framework contract unchanged.

Boundaries, not hidden gaps: the semantic classifier is a bounded model call;
after its retries and any registered fallback provider fail, the turn uses the
local feature classifier instead of a provider, so a persistent outage changes
the classifier's quality, not the contract's enforcement. No harness can make a
broken environment permit an operation; a declared read-only tool is retried
once on a transient failure, a persistent failure is refused as a completion
and surfaced, and the notice carries a one-click Retry that resends the reader's
own message once the environment is fixed. A complete persona is the reader's
explicit switch, drawn in General and in the permission menu; the compact
execution footer keeps the work-first contract in the prompt, and the badge
returns to the slot composition in one click.

## 10. Sources

- Codex: `openai/codex`, `codex-rs/core/prompt.md` and
  `gpt_5_codex_prompt.md`; measured from the desktop build's base
  instructions (`/Applications/ChatGPT.app/Contents/Resources/codex-cli` and
  the rollout records under `~/.codex/sessions`).
- OpenCode: `sst/opencode`, `packages/opencode/src/session/prompt/*.txt`;
  measured from the installed binary at `~/.opencode/bin/opencode` (the
  string begins "You are opencode, an interactive CLI tool that helps users
  with software engineering tasks.").
- DeepSeek Harness: `@deepseek-ai/dsh-system-prompt`,
  `@deepseek-ai/dsh-persona`, and the `dsh-tool-*` packages, extracted from
  `/Applications/DeepSeek Harness.app/Contents/Resources/app.asar` with the
  header parser used by the UI-mirror rounds (`data base = 8 + pickle size`).
- BSH: `crates/agent/src/agent/prompts.rs`,
  `crates/bsh/src/prompts.rs`, `crates/bsh/src/instructions.rs`,
  `crates/bsh/src/context.rs`.
