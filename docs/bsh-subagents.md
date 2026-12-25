# Subagents in bsh

## When the model writes instead of acting

One standing rule covers agent mail, and it is keyed on the mail tools rather
than on `spawn_agent` (`prompts::PEER_MAIL`), so an agent that can only read its
inbox still carries it:

- write when the answer needs another agent's own context or its own turn - a
  second workstream, a part that runs in parallel, work that outlives this turn,
  or a question only that agent can answer from what it already saw;
- do not write what the current turn can read, grep or run itself: a round trip
  costs a turn and loses context;
- nothing is injected into a streaming turn, so the message says an answer is
  expected, and an answer left only in the sender's own final reply reaches
  nobody.

## Behaviour

A parent turn can delegate a self-contained task to a child agent with its own
context. The model calls the async tool named `spawn_agent` with:

    { "description": "short title", "prompt": "complete task" }

The child receives:

- the parent turn's LLM config (model, endpoint, key, effort);
- a copy of the parent's tool registry at build time;
- a focused-subagent system instruction prepended to the parent persona;
- a fresh Agent session and context;
- no step budget at all: a turn - parent or child - ends when its model stops
  asking for tools, and the reader can stop it from the composer. The engine's
  `max_steps` exists only as an optional runaway guard for embedders that ask
  for one; BSH never sets it.

A build's child context (runtime snapshot, time context and workspace
instructions) is rendered once and shared by every child that build spawns, so
a batch of delegations reads the workspace instructions once, not once per
child.

A child at depth 0 or 1 receives the `spawn_agent` tool again, giving the bounded DSH
lineage tree: session root, children, and grandchildren. Depth 2 is the leaf.
At most three children run at once across the tree; the slot is reserved under
one lock, so a parallel batch cannot overrun it. A child has no wall-clock limit
of its own: it ends on the same rule as any turn - when its model stops asking
for tools - and the reader can stop the run.

The `spawn_agent` tool does NOT wait for the child. It returns immediately with a
`subagent_id` and `status: "running"`, and the child is detached on the runner's
Tokio runtime, so the parent turn keeps working while it runs. The child's final
message is delivered to the inbox of the agent that started it when the run
settles - success or failure - so the parent reads the answer with `poll_inbox`,
and a `send_agent_message` that passed `wait_seconds` returns it in that call. The child's
prompt says the same, and names `send_agent_message` as the way to reach the parent
before it finishes. The full result and the child transcript stay in the run
registry and the subagent menu.

Every parent turn also carries the roster, not only the tool results: a
`subagents` context block lists this conversation's runs with their id, title,
state and elapsed time, and says what each state means - read a done run's
answer with `poll_inbox`, read a failed run's error there, expect a running run
to report with `send_agent_message` or to settle. It is a live projection like the plan:
the next turn's roster replaces the previous row instead of stacking, and
`poll_inbox`'s own roster rows carry the same `status` and `elapsed_ms`. A waiting
parent therefore knows whether a child is running, done or failed without
spending a call, and the menu and the model read one registry.

A child is not a dead end once it starts: `send_agent_message` continues it. A message
to a running child lands in that run's inbox - the same non-injection rule a
streaming turn follows - so the child reads it when it next calls `poll_inbox`.
On a settled, stopped or restored child the message instead starts a new turn:
it reopens the run and continues the SAME conversation, with the child rebuilt
from the rows it produced (a stop drops its process, a restart never had one)
and seeded with them. Stopping a child is therefore not a dead end either;
delegate again only when the work needs a fresh context.

An exchange is one call only when the sender says so: `send_agent_message` defaults to
`wait_seconds` 0, which sends, returns the delivery status and leaves the answer
for a later `poll_inbox` read - a sender that does not need the reply never spends
the round trip. Passing `wait_seconds` (up to 300) waits and returns the answer
as `reply` instead. What counts as the answer depends on the address - the
mail a party writes back, the result a run settles with (or its error, reported
as `failed`), or a peer's settled task - and taking it removes it from the
inbox, so a later `poll_inbox` does not read it twice. A wait that runs out says
so and leaves the message in place; it never hides a recipient that already
failed.

Mail travels on the bus, not straight into a turn. `crates/bsh/src/mailbox.rs`
publishes an envelope on `bos/agent/mail`, and the mailbox that holds the
address writes it into the recipient's inbox - the same path mail from another
process takes, which is what makes an address reachable across processes. That
mailbox then confirms the write on `bos/agent/mail/ack`, naming the send it
wrote, and `deliver` returns only on that confirmation: a message another
process wrote is a delivery, and one no mailbox wrote is an error rather than a
claim of delivery. A sender that holds the recipient locally also reports how
much mail the inbox now holds; for a recipient in another process the count is
reported as unknown, because only the owning process can count it. The session
is one loopback endpoint with scouting off, so agent mail is never announced on
the LAN: the first mailbox on the machine serves it as a router and every later
one joins as a client. The router is not a preference - two peers joined to a
third peer cannot reach each other, so mail between processes would be dropped.
`BOS_MAIL_PORT` keeps two installations on one machine apart.

An envelope carries `id`, `from`, `subject`, `text`, `in_reply_to` and `at_ms`.
`id` is `<origin>-<seq>` - the writing mailbox and its counter - and it is the
handle both sides quote: `deliver` returns it as a receipt, so the sender knows
which message it is waiting on, and the recipient passes it as `in_reply_to`
when it answers. What the recipient reads also carries `reply_to` and
`how_to_reply`, the ready-to-call `send_agent_message` that answers this message, and a
finished child resumed through `send_agent_message` gets the same instruction inside its
prompt - the answer path travels with the message, so an agent rebuilt from its
own transcript can reply without being told the protocol first. A reply is thus
a normal `send_agent_message` with `to` set to the `from` it just read, plus the id it
quotes; nothing is inferred from `parent` or the roster, which only say who else
exists. A wait matches the answer by `in_reply_to` first and falls back to the
oldest message from that sender, so a recipient that forgets to quote still
answers instead of hanging the sender.

Waiting is a subscription too, not a poll. The inbox keeps one
`tokio::sync::Notify` per address, fired after the envelope is in it; the run
registry keeps one settle signal that `finish`, `fail` and `interrupt` fire, and
a settled run's answer fires it again after the delivery - so a waiter woken by
a settle finds the answer in its inbox instead of reading an empty one. The wait
itself does not depend on the child having written anything: a run that settles
with a result answers a `wait_seconds` wait even when it never called
`send_agent_message`, which is the case that used to run a sender to its deadline. A
waiting reader registers on the signal and then reads, so a
delivery that lands between the read and the wait wakes it instead of being
missed, and an answer is read the moment it exists - no 200 ms tick, no busy
loop, and a quiet recipient costs nothing until the deadline. A wait that has
two possible publishers (the mail a child writes back, or the result its turn
settles with) selects on both signals. Only a federated peer is still polled:
its answer is a task on a remote node, reached over HTTP on that node's clock,
so `poll_federation_delegation` keeps asking the peer rather than being told.

`kill_agent` is the stop control from the model side. It aborts the
child's detached turn, releases its slot immediately, drops any prompts queued
behind the turn, and marks the run failed with `interrupted by the parent
turn` so the menu and the audit agree about what happened. A run that already
settled is reported unchanged, and a run restored after a restart has no task
to abort, so the tool says that instead of pretending to have stopped it.

The reader has two stops, and the composer offers them as one group because
they end different things. **Stop turn** ends the turn that is running and the
children that turn started: the group's round control while a turn streams, the
session menu's Stop turn, the `/` card's Stop turn row, and `/cancel` in the
terminal. With a child open in the conversation, that child is the turn on
screen, so the same round control ends the child and nothing else - the child's
stop is its own turn's stop, not the session's. **Stop session** is the caret
beside that control, and the menu it opens names both rows: it ends everything
the conversation still runs, which is the live turn plus every child agent at
any depth, the agents a settled turn left behind included. The round control
stays the default action, so the common stop is still one click. The session
menu's Stop session, the session row's stop box and `/stop` in the terminal are
the same stop. The caret outlives the stream with the work it names: a settled
turn can leave agents running, and then the round control has nothing to end
while the session stop still has work. In the terminal, `/cancel` with no live
turn reaches those leftover children instead of refusing, and `/stop` remains the
whole-session stop. `/subagents stop` stays available for the child agents alone,
and a Host shutdown sweeps whatever is left, so no child outlives the
conversation that started it.

The child's tools still carry the parent session and policy principal, so the
same workspace policy, permission ceiling, path scopes and builtin Rego modules
apply to a child.

## Model guidance

Every parent turn that carries the `spawn_agent` tool also gets a standing system
prompt section and a split-first tool description, so the model knows the
intended way to handle a large job:

- if the work has two or more independent workstreams, split it;
- state a short plan naming those parts;
- call `spawn_agent` once per part with a complete prompt (goal, paths/context,
  constraints, expected output format, what to report);
- run at most three children at once, then later waves;
- reconcile the results and do final verification in the parent.

The guidance explicitly excludes trivial single steps and tightly coupled
sequential work. A leaf child does not inherit the delegation instruction,
because it has no `spawn_agent` tool.

The child behaves like a normal agent to the reader. Selecting it opens its
transcript, the composer stays available, and a submission is handled the way a
session's own submission is:

- while the child still streams, the prompt is queued behind that turn. It is
  drawn after the transcript as the reader's next row (view-only: a saved child
  never carries a prompt no turn answered) and starts a child turn of its own
  when the current one settles, one prompt per turn;
- a prompt sent to a settled child continues the SAME child agent while its live
  process exists, and otherwise rebuilds the child from its saved Session - same
  model, same tools, same focused-child persona, stored history replayed - so a
  restart is not a dead end;
- the prompt is never redirected into the parent conversation, and the round
  stop ends the child on screen rather than the parent turn behind it.

A refusal - the spawn policy, a missing credential - is said once and the
waiting prompt is dropped rather than retried on every tick.

## Registry

crates/bsh/src/subagent.rs holds the shared registry. Each run records:

- id, root session, direct parent, depth, title, prompt;
- Running/Done/Failed;
- start/finish time;
- prompt and completion tokens from the child's last usage report;
- result or error;
- the child's full flattened transcript (user, assistant and tool rows).
  Adjacent identical assistant rows are collapsed defensively; the engine also
  records exactly one assistant row per final answer.

The header reads only the runs belonging to the active session. A run remains in
the registry after its parent switches away.

The registry exposes two views. `SubagentRun` is the full row, transcript
included; it is read when a child view opens, when a queued prompt starts (only
for the run that actually has one), and when a settled run is saved.
`SubagentHeader` is the render view: the same identity, status, timing and
usage without the transcript, with the final answer and the task prompt clipped
to the menu's hint lengths. The header chip and its menu, the task graph, `is_streaming`, the child
clock and the one-second persistence sweep read headers only, so a frame or a
tick never copies a child's history to draw a count. The open preview caches the
revision it was built at and rebuilds only when the revision moves.

## Delegation backends

A run is bound to a backend (`SubagentBackend` in `subagent.rs`). The built-in
backend - a local child BSH Agent that inherits the parent's model, policy and
tools - is the default and the only one that runs today. The seam is what lets
an external backend own a child without the registry learning a second life
cycle; the ACP Client (`crates/bsh/src/acp`, RFC ACP-12) is the first such
backend.

The registry owns the run row, the slot, the transcript and the status, and asks
a backend only where the answers differ:

- the kind - the persisted spelling the run records (`builtin`, `acp`);
- `hosted_locally()` - whether BSH hosts the turn in this process. A local child
  is stopped by aborting its task, reopened for a follow-up and rebuilt from its
  own rows; an external child is none of those, so a stop would be a request
  over its connection (RFC ACP-15) and a follow-up must travel the same way
  (RFC ACP-16).

Everything that used to assume a local child asks `hosted_locally()` first: the
registry refuses to queue or reopen a follow-up on an external run, `interrupt`
reports "not stopped here" instead of claiming a stop it did not make, and
`send_agent_message`/`kill_agent` say so instead of rebuilding a local child over
a transcript BSH only mirrors, and the composer refuses the prompt with its own
notice rather than the generic "still running" one. Until the ACP Client lands,
nothing creates an external run; a save that names one still restores and still
behaves as above.

## Persistence

A child is saved exactly like a parent conversation: a Session JSON document and
the same Parquet transcript log under the workspace's session directory. The
document carries a SubagentMeta block (root, direct parent, depth, status,
prompt, token counts, timestamps, result or error, and the backend binding -
kind plus, for an external child, the connection and remote session id); the log
carries the full transcript and the tool rows the trajectory reads.

Child Sessions are hidden from the left pane; the subagent selector is their
only entry point. On startup the store is read normally, each child Session is
rehydrated, its
transcript is flattened back into the menu registry, and the menu is restored
with the same titles, counts, statuses and transcripts. Run ids are UUIDs, so a
restart cannot collide with an earlier child's file.

A follow-up uses the live child Agent while it exists. After a restart the
registry restores only the transcript, so the first prompt rebuilds the child
from its saved Session (see the rebuild note above; the model's `send_agent_message`
rebuilds from the run's own rows on the same principle). The registry no longer
evicts settled runs, so a child stays continuable for the life of the process,
and a stopped run is continuable too: the stop drops its process, not its
conversation.

## UI (DSH mirror)

The header carries the SubagentHeaderLineage trigger:

- 14x14 activity slot (spinner while running, dot when settled);
- the selected child's title when a child is open;
- a count label such as "25 subagents" (or "1 subagent") while the parent is
  showing;
- 12px chevron, min-height 28, radius 8, gap 4, title capped at 244px.

The trigger is a selector over the session's child runs, not a run itself. It
never renders a synthetic "Subagents" run name and never the root conversation.
The selected child also appears in the title breadcrumb and as the 600-weight
menu row.

Its menu is 336px wide (max 400, max height 560) and lists only child runs:
top-level children start flush left, grandchildren indent by 16px. Each child
row is min-height 44 with:

- activity state;
- title (weight 600 for the current run);
- prompt summary at 10px;
- a right-aligned metrics column: tokens on row one, duration on row two.

Clicking a child selects it. The title row's parent/child breadcrumb returns to
the conversation.

The main column is data-driven: selecting a child materializes its transcript as
a transient Session (the same model a normal conversation uses) and that Session
becomes the active view model. Chat and Trajectory are the existing renderers,
unchanged: the child gets the same user bubbles, markdown, reasoning blocks, tool
cards, turn rail and trajectory rows as the parent.

There is no subagent-specific transcript component. SubagentView holds the run
id, the parent title and the Session; active_session returns that Session, and
the title row adds a parent/child breadcrumb. The normal composer is kept, so the
reader can continue the child. Send routes the draft to the selected child, not
to the parent; the child's answer is appended and the view stays on the child.
Switching sessions clears the child view.

The child react call runs on the Runner's Tokio runtime, never on GPUI's
executor: the engine awaits a Tokio timeout for the LLM call, and GPUI's
executor has no Tokio reactor. The UI task only awaits the runner JoinHandle.

The child react call runs on the Runner's Tokio runtime, never on GPUI's
executor: the engine awaits a Tokio timeout for the LLM call, and GPUI's
executor has no Tokio reactor. The UI task only awaits the runner JoinHandle.

## Limits

- The child transcript is streamed live (text, tool calls, tool results and
  usage) and the settled Agent session is the authority; reasoning chunks are
  not part of the persisted ChatMessage model.
- Child sessions are not listed in the left pane, by design. The child runs
  inside the parent turn; a follow-up is a new child react call, not a steer
  into a running parent turn.
- A child turn is TEXT: the child's composer accepts a prompt, while attachments
  and the slash commands (including `/compact`) stay the parent conversation's.
- A child can be continued for the life of the process, and after a restart the
  first prompt rebuilds it from the saved Session. The rebuilt child is a new
  process: its pre-restart tool arguments are replayed as capped history rows,
  so a tool call whose result was truncated stays truncated.
- Token figures update from stream Usage events; while none has arrived the
  header shows a rough estimate (~prompt/4 + 2k).
- A run is painted by a 100ms child clock, not the 1s jobs clock. Settled runs
  are not evicted.
