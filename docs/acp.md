# bsh as an ACP agent

`bsh acp` speaks the [Agent Client Protocol](https://agentclientprotocol.com)
over stdin/stdout, so an editor that hosts ACP agents can drive BSH. The
adapter is not a second runtime: every method it answers is a command to a
Runtime Host - the one already serving its data directory, or the one this
process starts for the folder - and every update it sends is a fact that Host
journalled. An editor turn is an ordinary BSH session with one history and one
approval record per folder.

`bsh acp connect` is the same protocol in the other direction - BSH launching an
external Agent - and is documented under [BSH as an ACP client](#bsh-as-an-acp-client).

Design and scope: [RFC: ACP integration on the shared BSH runtime](./rfc/acp-shared-runtime.md).

## Launch

    bsh acp [--data-dir <dir>] [--workspace <dir>] [--echo]

- Without `--workspace` the agent serves the folder the editor started it in,
  which is the folder the editor has open and the `cwd` its `session/new` names;
  a `session/new` for any other folder is refused with `unsupported_cwd` instead
  of quietly running turns outside the boundary the Host enforces. `--workspace`
  pins the folder outright, for a client that starts the agent elsewhere and
  still wants a fixed project. There is no project-root search above the folder
  the editor named: opened on `<project>/target/debug`, the agent serves exactly
  that directory, so a file a turn writes lands in the tree the editor shows
  instead of a parent the reader never opened. `bsh tui` is the surface that
  walks up, because a shell can be started in any subdirectory of a checkout.
- One Host serves one workspace, and the lock, journal and endpoint record under
  a data directory belong to that one Host. A data directory every folder shared
  would therefore belong to whichever editor started first, and the second
  editor's `session/new` would be refused with `unsupported_cwd` for its own
  folder. So the agent keeps its state per workspace, in
  `<bsh data dir>/runtime/workspaces/<folder>-<digest>` (the digest is a hash of
  the canonical folder path, which keeps `work/api` and `play/api` apart). Two
  editors on two projects run side by side, each behind a Host that serves its
  folder; two editors on one project attach to one Host and read one history.
- The Host is the authority on the folder, not this process, and attaching to a
  Host another BSH surface started means serving *its* folder. That is what a
  shared `--data-dir` buys: naming the directory `bsh host` or `bsh tui` runs
  there joins their Host instead of starting one for the folder - and then a
  `session/new` for a different folder is refused, with both folders in the log.
- `--data-dir` names the state directory outright, for a client that needs its
  own. The agent attaches to the Host that already serves it and starts one only
  when none is running; it never stops a Host it did not start.
- `--echo` swaps the real executor for the deterministic echo executor, which
  is what a smoke test or a protocol client wants.

A `session/load` or `session/resume` for a session this folder does not hold is
answered by the Host of the folder that does. An editor closed in one project
and opened in another asks for the threads it had there, and they live in the
folder that created them; refusing them by `cwd` left those conversations
unopenable. The id is looked up in the folders this machine has served (the
`workspaces/` records a Host writes, plus the window's registry), that folder's
Host is reached on the way - attached to when one serves it, started when none
does, and stopped again when this connection ends - and from then on every
command and update of that session belongs to it. The `cwd` a load carries may
name either folder: the one the editor has open or the one the session really
runs in. A session no folder holds is still refused, by id.

stdout carries JSON-RPC frames only. Diagnostics go to the Host's log file
(`<data dir>/../log/bsh-acp.*`), never to the terminal, so no debug line can
land in the middle of a frame.

## Editor configuration

Zed, in `settings.json`:

```json
{
  "agent_servers": {
    "bsh": {
      "command": "bsh",
      "args": ["acp"]
    }
  }
}
```

Any other client that launches an agent as a child process over stdio works the
same way; the agent needs no port, no token and no discovery file of its own.
Zed starts the command inside the folder it has open, so the agent serves that
project without an argument. A client that does not start the agent in the
project directory should pass `--workspace`.

## What the agent supports

Every agent-side method the stable v1 schema ships ungated is answered from the
Host; nothing is advertised that is not dispatched, because a capability is its
presence in `initialize`'s answer.

| Capability | State |
|---|---|
| `initialize`, protocol version 1 | yes; a version the agent does not speak is refused with the reason |
| `authenticate`, `logout` | no login methods are advertised, and either call is refused by name |
| `session/new` | yes; the ACP session id *is* the Host's session id, and the thread is named by its first prompt |
| `session/load` | yes (`loadSession: true`); the session is adopted and its transcript replayed as updates |
| `session/resume` | yes; adopted without replay, for a client that already drew the conversation |
| `session/list` | yes; the Host's own session list, newest activity first |
| `session/delete`, `session/close` | yes; permanent removal and release from this connection |
| `session/set_mode` | yes; the ACP mode is the Host's permission mode, and a mode changed elsewhere arrives as `current_mode_update` |
| `session/set_config_option` | yes; the model selector - offered whenever the Host resolves at least one model, and absent rather than empty when it resolves none - and a model changed elsewhere arrives as `config_option_update` |
| `session/prompt` | yes; one outstanding prompt per session, a second is refused as a conflict, never queued |
| `session/cancel`, `$/cancel_request` | yes; the session form and the request-id form both end the turn with `cancelled` |
| prompt content | text, `resource_link`, `resource` (embedded, `embeddedContext: true`) and `image`; a link becomes a markdown reference in the turn's words, embedded text becomes the turn's words inside a fence, a picture becomes one of the Host's own attachments. A prompt is measured against the frame bound the Host advertised at handshake, and pictures against the contract image ceilings (20 images, 20 MiB decoded each, 30 MiB encoded per message); a prompt past either is refused with `message_too_large` before anything reaches the Host |
| `session/update` | message chunks, thought chunks, tool calls, plan entries, `current_mode_update`, `config_option_update`, `session_info_update`; an `ask_user` call carries its questions under `_meta` (see [Questions](#questions)) |
| `session/request_permission` | yes; a Host approval becomes one permission request the editor answers |

A new thread is named by its first prompt, not by the folder the editor runs in:
`session/new` opens the chat under the untitled label every BSH client uses, and
the first `session/prompt` renames it through the Host *before* the turn starts,
so the name arrives as `session_info_update` and the row a terminal's
`session/list` returns carries the same title. Naming a thread after its working
directory instead gave every editor's first thread the same word, and a rename
no event carried was one no editor ever heard. A thread opened by attaching a
file rather than by typing is named after that file's own name (`README.md`),
never after the fence its content rides in.

A deletion travels only as `session/delete`. The Host keeps a session, its
transcript and its row in every other client's list until a request says
otherwise, so an editor that drops a thread from its own history without sending
one leaves the session behind; the connection's closing log line names how many
of its sessions remain. `session/close` is not a deletion: it releases a session
from one connection and keeps everything. Upstream Zed 1.29 sends both; a fork
or an older client that sends neither leaves the rows in place, and a request
this adapter does not answer is logged by name rather than ignored.

Refusals carry a typed `data.code` so a client can react instead of parsing
prose: `not_initialized`, `conflict`, `not_found`, `unsupported`,
`unsupported_cwd`, `unsupported_mcp_servers`, `unsupported_authentication`,
`unsupported_additional_directories`, `unsupported_system_prompt`,
`unsupported_content_block`, `unsupported_image_type`,
`unsupported_resource_blob`, `invalid_prompt_block`, `message_too_large`.

Context an editor attaches arrives with the turn. `initialize` advertises
`promptCapabilities.embeddedContext`, so a client sends the content itself
rather than a link the agent cannot open: Zed inlines every `@`-file, selection
and terminal reference that way, including references under its own `zed://`
scheme that no outside process could read. Embedded text joins the turn's words
inside a fence one backtick longer than any run in it; embedded picture bytes
become an attachment, exactly as an `image` block does. The Host's own automatic
context - the runtime snapshot, `AGENTS.md`, the working plan, memory recall and
the time context - rides every ACP turn too, because an ACP turn *is* a Host
turn.

What is deliberately not offered: audio prompt blocks and embedded resources
whose bytes are not a picture (the Host has no channel for either),
client-supplied MCP servers, a second working directory, a client-supplied
system prompt, and the methods the schema gates behind `unstable_*`
(`session/fork`, `session/status`, `providers/*`, proxy chains). Each is
refused by name or left unadvertised rather than silently accepted, so an
editor never believes something took effect that did not.

## Questions

BSH's `ask_user` tool is how a turn asks its reader to pick between options, and
it is not a request: the call returns `{"status":"presented"}` the moment the
questions are shown, and the answer arrives as the reader's next message. Over
ACP that message is the next `session/prompt`, so the adapter has nothing to
block on and sends no client-bound request for it.

What it does do is mark the call, under the `_meta` member the protocol reserves
for extensions, so a client that reads the mark can draw the options as buttons
instead of one more anonymous row:

```json
{
  "sessionUpdate": "tool_call",
  "toolCallId": "<execution>:<step>",
  "title": "Ask: Which shape should the parser take?",
  "kind": "other",
  "status": "in_progress",
  "rawInput": { "questions": [ { "question": "…", "options": ["…", "…"] } ] },
  "_meta": {
    "bsh.askUser": {
      "questions": [
        { "question": "Which shape should the parser take?",
          "options": ["Hand-written", "Generated"],
          "multiSelect": false }
      ],
      "answers": "next_prompt"
    }
  }
}
```

- `title` is the first question on one line, so even a client that ignores
  `_meta` shows the question rather than `ask_user call`.
- `questions` is the same parse the window and the terminal draw
  (`model::QuestionBlock::from_tool_args`), so the three surfaces cannot
  disagree about which items count as a question.
- `answers: "next_prompt"` is the whole answer contract: what the reader picks
  is sent as the next `session/prompt` for that session, and the turn that asked
  has already ended (`end_turn`) while it waits.
- Everything else is unchanged. The call keeps kind `other` and settles with a
  `completed` `tool_call_update`, no `_meta` is sent on any other call, and a
  client that does not read `_meta` sees exactly what it saw before. Nothing in
  the Host, the window or the terminal changes: those surfaces answer from the
  card they already draw.

## Approvals

The Host owns approval. When a turn needs one, the adapter sends
`session/request_permission` carrying the action, its scope, its capability and
its risk class, and offers exactly two options - `allow` once or `reject` -
because the Host's approval is digest-bound to that exact action. The editor's
answer is what settles the action the executor is waiting on; a stale or
unknown option is treated as a refusal. A decision read from the window or a
terminal is visible to ACP, and the reverse.

## BSH as an ACP client

`bsh acp connect` is the other direction: it starts one external ACP Agent,
negotiates the protocol version and reports what that Agent says it supports.
With `--prompt <text>` it then creates a session in the approved working
directory, sends one turn and reports what came back. The same code is the seam
BSH's delegation uses for an external backend; the command is how a user points
it at one agent before any of that is wired up.

    bsh acp connect --program <path> [--arg <v>]... [--env <N>=<v>]... \
                    [--cwd <dir>] [--name <label>] [--check] [--digest <hex>] \
                    [--prompt <text>]

Nothing is started without `--digest`. `--check` validates the declaration and
prints the digest a user approves; the printed lines are the whole command -
program, working directory, and the NAMES of every variable that will reach the
child - and never a value.

What the launch policy enforces before any byte reaches a pipe:

- **The executable is an absolute path to a file that is executable.** A bare
  name is refused, because PATH resolution is a search order rather than an
  identity and the approval binds a path.
- **No shell, ever.** Every `--arg` is one element of the child's argv, so
  `$(...)`, `*` and spaces stay literal words instead of becoming instructions.
- **An owned environment.** The child gets the documented platform baseline
  (`PATH`, `HOME`, the locale and temp variables) plus the variables named with
  `--env`. The vault, provider keys and unrelated credentials are not filtered
  out of it - they are never copied into it.
- **One approval per exact command.** The digest covers the program, the
  arguments, the variable NAMES and the working directory, so a changed
  executable path or one added argument makes the old digest stop matching. A
  variable's *value* is deliberately outside the digest: rotating a secret must
  not force a new decision, and an approval must never have to show one.

The connection is bounded in both directions: a frame from the Agent is capped
at one megabyte and its stderr is drained into the log one bounded line at a
time, so a child cannot wedge itself by filling a pipe. A version other than 1
is refused by name rather than assumed. The Client advertises no filesystem and
no terminal capability, so an Agent has no callback to make and one that asks
before the handshake is reported as a protocol failure.

A turn is followed to its own answer. Every `session/update` naming that session
is recorded - the streamed text and the tool calls by id - and a turn that runs
out of time is reported as a timeout after BSH asks the Agent to cancel, rather
than silently left running. What an Agent asks for *during* the turn is always
answered, because an unanswered request blocks its own turn:

- a **permission request** is answered `cancelled` and listed in the report. It
  is a refusal, not a pending decision: there is no approval channel on this
  path until RFC ACP-14, and pretending to wait would hang the Agent.
- **anything else** (a filesystem or terminal callback) is answered
  `method not found`, because this client advertised no capability that would
  answer it.

A `cwd` is a working directory, not a sandbox: the launch policy records it
because it changes what the child reaches, and does not claim it confines the
child. The sandbox that would have to prove that is RFC ACP-02, an open P0
gate, and until it closes BSH starts external agents only when a user names one
and approves the exact command it runs.

## Not yet implemented

- The rest of the ACP *Client* role: a session is created and one turn is driven
  end to end, but the external Agent's updates are not yet projected into BSH's
  subagent presentation, its permission requests do not yet reach a BSH
  approval, and its transcript does not yet persist as a BSH delegation (RFC
  ACP-13 … ACP-16).
- ACP v2: the adapter negotiates v1 only until v2 leaves draft.
