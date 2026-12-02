# Conversation engine

Runs conversations natively on the runtime's append-only `Log`. Every fact is
an entry and all state is read back from entries with filters: there are no
records to update and no leases. A conversation is a `chat`, an `agent` (a
child that a call spawned, with a `spec` as its second entry) or a `workflow`
(a child ledger, with a `launch` as its second entry).

`Engine` holds the log, one workspace and the host's ports. The host supplies
each conversation's model (`contracts::model::Provider`, a profile name and
request options with its instructions) and its `ToolSet`, and may render
incoming messages its own way. Tool names, descriptions, prompts and roles
all come from the host; the engine's own notices are mechanism text, worded
as FCA words them.

- Messages are `contracts::session::SessionMessage` values whose position is
  their log position, filed with opaque host `data`, a `source` and whether
  they wake the conversation. Delivering a message again by its id joins the
  first delivery; different content under the same id is a conflict.
- A turn runs under the conversation's hold. It seals what a dead turn left
  open as interrupted, never repeating it; runs the newest reply's unstarted
  calls, each claimed with a `call` entry and answered by one result; and
  makes model requests while input is pending or a failed request is due.
  Each request's `model` entry lands exactly after the snapshot it covers,
  streamed output becomes durable `output` entries, and the reply commits
  only if no operator input, stop or cancel landed meanwhile. Operator input
  steers: the partial reply is sealed and the turn goes again. A stop ends
  the running request or batch, and results of a batch that a stop, a
  recovery or a terminal result ended wake nothing. A turn that sees another
  worker write as a turn stops writing at once.
- Tool arguments are recovered from fenced or embedded JSON and checked with
  `tools::ArgumentSchema` before a handler runs with trusted context. A
  terminal result, a stop or a cancel skips the rest of the batch; three
  identical batches of schema failures end the turn with a continuation. An
  asynchronous tool answers with a handle: its result is the receipt plus a
  `pending` entry, and `Engine::answer` later delivers the real result, which
  wakes the conversation. An answer that arrives before its handle is
  recorded waits for it while the call runs.
- Provider failures are retried in the turn after 1, 2 and 4 seconds, longer
  when the provider asks, up to 60. Then a transient failure continues
  automatically after 30·2^(n−1) seconds, at most 300, and a client-error
  rejection blocks the conversation until new input arrives. Both are `status`
  entries, with a notice the model reads; input past the input the failed
  request covered lifts them. A supervising conversation is told at attempts
  1, 4, 16 and 64 and on a block, in the same append.
- `Worker` watches the log, scans at start and now and then, wakes retries at
  their time and runs turns, reopening its watch after a failure. Any number
  of workers can share a log.

## Sub-agents

A sub-agent is a child conversation. Its `spec` (`AgentSpec`) holds its role,
input kind (`conversation` or `one_shot`), completion mode (`text` or
`explicit`) and contract, allowed tools, model profile, delegated budget, the
conversation it `returns_to`, the call that spawned it and, for a phase
agent, its workflow binding. The host registers the engine's control tools
under names and descriptions it chooses: `SpawnTool`, `CompleteTool`,
`AskTool`, `MessageTool`; each offers its argument schema.

- Spawning (the tool, or `Engine::spawn`) runs the host's `authorize_spawn`,
  narrows the tools to what the caller may use, and checks the limits in
  `Settings`: depth (`max_depth`, a chat's children at depth zero), pending
  or running children (`max_children`), and a budget no more than the caller
  has left after its unfinished children. The child, its assignment and the
  caller's `pending:<child>` land with the call's result; the call is
  answered at once with the handle.
- A child ends with one `status:end` entry, and `return:<child>` tells the
  conversation it returns to how it ended, answering its pending entry and
  waking it. A text-mode agent completes when its turn ends in a text reply
  with nothing outstanding. An explicit-mode agent completes through the
  completion tool, whose argument `Host::validate_result` checks; a rejection
  is a failure the agent repairs. A phase root agent or one-shot agent that
  ends in prose gets a repair continuation; other explicit agents stay open.
- Asking the operator records the question as the call's terminal result and
  a `needs_input` status, unless asynchronous returns are pending. Operator
  input (`Engine::send`) reaches a conversation agent any time and a one-shot
  agent only while it waits for its answer; `Host::accepts_input` refines it.
  A workflow run takes steering instead.
- `Engine::cancel_tree` cancels a conversation and its descendants and
  answers each pending entry awaiting them. `Engine::message_agent` delivers
  an agent message (`agent-message:<digest>`) within FCA's rules: declared
  targets, the same parent and phase attempt, the same phase owner for
  participants, a current attempt and steering epoch.
- `Engine::agent` and `Engine::agents` are the tree view: role, kind,
  status, parent, return target, run, phase, attempt, profile, tools, budget.

## Workflows

A workflow run is a child conversation used as a ledger; its turn is a graph
driver instead of a model. `Host::workflow` returns registered `Definition`s:
agent phases (`conversation` or `one_shot`, with role, tools, prompt and
completion contract), deterministic phases and terminal phases with an
outcome, named routes `{phase: {route: [destinations]}}` to input ports, and
the initial phase. The `workflows` crate validates the topology and replays
accepted completions into the frontier. A definition's `Extension` is where
FCA's framework plugs in: `validate_launch`, `state`, `seed`, `participants`,
`execute`, `validate` and `report`.

- `LaunchTool` or `Engine::launch` creates the run with its `launch` entry
  and the caller's `pending:<run>`, under the same limits as a spawn.
- Each driver pass folds the ledger, so recovery after a restart is folding
  it again. It enters each frontier phase once per attempt (`phase` entries
  `entered`, `invoked`, `completed`): an agent phase spawns its root agent
  (`<run>:<phase>:<attempt>`) and any participants as children of the run;
  a deterministic phase records `invoked` before `Extension::execute` and
  `completed` after. An invocation without a completion is an unknown outcome
  that blocks the run and never runs again, unless the phase is replay-safe.
- `PhaseCompleteTool` completes a phase from its root agent only: the attempt
  must be current and the completion derived under the run's newest steering
  epoch; the extension, the required fields and the routes check it. It lands
  with the agent's end in one append conditioned on the ledger. A terminal
  phase writes `finished`, ends the run and delivers its outcome to the
  caller; a phase agent that ends unfinished fails the run.
- Controls: `start_workflow`, `stop_workflow` (no new phase is entered until
  it starts again), `Engine::cancel_tree`, `fail_workflow` and
  `steer_workflow`, which records the next epoch and delivers the steering
  message to the active phase agents as operator input, cancelling nothing
  already submitted. `Engine::run` is the run's view (state, active phases,
  epoch, steering ids, job handles) and `Engine::run_events` its ledger,
  each entry's position its cursor.

## Files

- `src/entries.rs` lists every entry kind, id and body.
- `src/state.rs` derives pending input, outstanding calls and returns, and
  whether a conversation is runnable, waiting, scheduled or blocked.
- `src/context.rs` projects messages for the provider with
  `provider-projection`. Compaction will start it from a checkpoint.
- `src/tools.rs`, `src/model.rs` and `src/turn.rs` run calls, model requests
  and turns; `src/turn.rs` ends each turn through the agent completion hook.
- `src/conversations.rs` creates, reads, controls and deletes conversations.
- `src/agents.rs` spawns, completes, asks, cancels, messages and views
  sub-agents, and holds the control tools.
- `src/workflows.rs` holds definitions, launches, the driver, controls and
  views of workflow runs, and the launch and phase completion tools.
- `src/worker.rs` runs turns as work arrives.
- `tests/` runs the engine on `MemoryLog` with a scripted provider and test
  tools (`tests/control` registers the control tools and a test workflow
  extension), and a few scenarios on PostgreSQL in the test database that
  `scripts/postgres.ps1` starts.
