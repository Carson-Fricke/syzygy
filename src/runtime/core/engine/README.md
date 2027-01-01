# Conversation engine

Runs conversations natively on the runtime's append-only `Log`. Every fact is
an entry and all state is read back from entries with filters: there are no
records to update and no leases. A conversation is a `chat`, an `agent` (a
child that a call spawned, with a `spec` as its second entry) or a `workflow`
(a child ledger, with a `launch` as its second entry).

Each agent has a serializable `AgentSpec` and explicit `AgentConfig` selections.
Every host supplies `Host::resources` for the current conversation and assignment.
A new phase can declare a different model or tool subset. Later turns use its
recorded selections. The host supplies available accounts and handlers, and the
compiler validates selections against that catalog. Summary instructions come
from the profile. The engine records a definition by hash, appends changes in
facts separately, and claims a request and its resolution atomically under the
conversation and workflow guards. `configuration_at` folds historical rows
without provider access. `assignment_config` reads the definition and selections.
A restarted call checks its originating declarations before using any
handler. Live text goes to `Host::output`.

`Engine::change_config` saves other selections, or another definition where
`HostPolicy::replace` allows one, and sends nothing. The next request carries
them. A provider with `Support::incremental` can accept reasoning or instruction
updates after the context already sent. Otherwise reasoning is a request
option, as is Fast mode. Changes to permissions update the local policy and
append a notice. `Engine::reprocessing` identifies changes of destination,
model, harness, tools or non-incremental instructions that need another pass
over the conversation. `Speed` and `ContextSize` select a model's
faster service and how much of its context window a conversation may fill. A
stored definition leaves both out while they are unset, so older definitions
keep their hashes. `AgentConfig::values` reads the settings in effect.

A `ToolSet` offers
its tools in the host's namespace, or at the top level
(`ToolSet::top_level`), where each goes by its own name as a provider's
native tools do. A free-form tool (`ToolSet::add_freeform`) takes the model's
text as its input, held to a format such as a grammar where the provider
supports one; its handler reads the text as the argument `input`, also when a
model offered the tool as a function sends `{"input": ...}`. The engine's own
notices are mechanism text, worded as FCA words them. Hosts read what the
log means through the typed reads (see below); `Engine::entries` reads raw
entries by window and kind for export and debugging, and `ids` names them:
an invocation is the position of its `model` entry, and its reply is
`reply:<invocation>`.

- Messages are `contracts::session::SessionMessage` values whose position is
  their log position, filed with opaque host `data`, a `source` and whether
  they wake the conversation. Delivering a message again by its id joins the
  first delivery; different content under the same id is a conflict.
- A turn runs under the conversation's hold. It seals what a dead turn left
  open as interrupted, never repeating it; runs the newest reply's unstarted
  calls, each claimed with a `call` entry and answered by one result; and
  makes model requests while input is pending or a failed request is due.
  Dispatch requires a fresh claim. Joining a claim or reconciling a lost
  acknowledgement never authorizes another external call. The store checks
  the turn hold in the same transaction that publishes a result.
  Each request's `model` entry lands exactly after the snapshot it covers,
  with what the provider sends when it keeps an audit (`Transport::audit`).
  Streamed output becomes durable `output` entries, read on a thread of its
  own so output that waits is stored while the provider is idle, and the
  reply commits only if no operator input, stop or cancel landed meanwhile;
  controls are polled even while opening a request or awaiting a frame.
  OpenRouter and Responses drop outstanding HTTP reads when the request
  lifetime ends. Operator input steers the turn. The stream
  is dropped, the partial reply is sealed and the turn goes again. A stop ends
  the running request or batch, and results of a batch that a stop, a
  recovery or a terminal result ended wake nothing. A turn that sees another
  worker write as a turn stops writing at once. `Engine::turn_now` runs a
  turn that goes now: a model request even without new input, and work a
  continuation holds for later at once.
- A host port that cannot answer now (`model` or `tools` returning an
  `Interruption`, such as an unreachable tool catalog) continues the turn
  later with the host's failure, as a transient provider failure does; a
  batch it holds off waits unclaimed. Any other host error fails the turn.
- Tool arguments are recovered from fenced or embedded JSON and checked with
  `tools::ArgumentSchema` before a handler runs with trusted context. A
  terminal result, a stop or a cancel skips the rest of the batch; three
  identical batches of schema failures end the turn with a continuation. A
  failed call's result carries its failure; its text is only what the tool
  said. A reply's calls run with the tools its request offered when the same
  turn made the request, and the host is asked again otherwise. A reply's
  content names its source `agent`; its entry's source is the model. A
  handler error that stops the turn (`ToolError::stop`, for a host
  that is stopping) records nothing: the call stays open, as if its worker
  had stopped, and the next turn seals it as interrupted. An
  asynchronous tool answers with a handle: its result is the receipt plus a
  `pending` entry, and `Engine::answer` later delivers the real result, which
  wakes the conversation. An answer that arrives before its handle is
  recorded waits for it while the call runs.
- A tool returns text and, after it, `parts` the model also reads: images
  and structured data (`contracts::model::Part`), kept as the result's
  `parts`. The model gets each call's results as one neutral `ToolOutput`,
  the rendered text and then the parts, failed when a result says
  `ok: false`, and each adapter maps it onto its wire. A tool also reports
  what it did as normalized `ToolEffect`s: a file change with its diff, a
  command with its exit code and output, a plan update. Each lands in the
  result's append as an `effect:<call id>:<n>` entry beside the call. No
  model reads them; hosts read them as `Fact::Effect` events and on each
  transcript call, and a result's parts on `CallResult::parts`.
- Each `model.end` entry records the invocation's `outcome` in its body and
  metadata. Provider outcomes are `completed`, `filtered`, `truncated` or
  `failed`. Steering, stops and other engine interruptions remain
  `interrupted`. When reported, `usage` contains token counts for that single
  request. Omitted counts are unknown. Cached and reasoning counts are
  included in input and output totals respectively. A completed reply keeps
  its native replay data on the outgoing message. An unsuccessful request
  keeps the provider's native `evidence` on its end entry. Partial output
  from a filtered or truncated request never dispatches tools.
- A filtered response blocks the conversation until fresh input arrives.
  Hosts can render guidance for a smaller step from the recorded truncation.
  Transient failures and truncations retry in the turn after 1, 2 and 4
  seconds, longer when the provider asks, up to 60. The turn then continues
  automatically after 30·2^(n−1) seconds, at most 300, and a client-error
  rejection blocks the conversation until new input arrives. Both are `status`
  entries, with a notice the model reads; input past the input the failed
  request covered lifts them. A supervising conversation (the one an agent
  returns to, or its parent; for a phase agent, the conversation that
  launched its run, since a run never runs a model) is told at attempts 1,
  4, 16 and 64 and on a client rejection, in the same append. Fatal provider
  faults of phase executors remain visible on the phase and propagate to the
  workflow host. The caller hears the run's outcome once.
- `Worker` watches the log, scans at start and now and then, wakes retries at
  their time and runs turns, reopening its watch after a failure. Any number
  of workers can share a log.
- Context compaction is FCA's, for a host that returns a `Compaction` (a
  `ContextPolicy` with FCA's budgets, and its summary instructions). Before
  each model request the engine estimates the whole request, instructions,
  tools and replay evidence included, with `Host::estimate_tokens`: a third
  of the UTF-8 bytes unless the host counts otherwise. An image in a result
  counts as 1,600 tokens whatever its size, and a summary request reads that
  it was there without its bytes. By default, starting at half the window,
  a `notice:usage:` notice reports the estimate once per 5% band. It
  never wakes the conversation or covers input. Profiles can disable new
  estimates and their replay with `Profile::usage_notices`. Capacity checks
  still run. A profile can format its own reminder from a tool batch's
  recorded usage in `Profile::prepare_tool_results`. When the model called the
  compact tool (`ToolSet::add_compact`, under the host's name; its `focus`
  reaches the summary as data) or the request would pass the input limit,
  the oldest consumed history is summarised by the same model without tools,
  under the summary budget, with the history sent as one item of data. Only
  whole groups of requests and their results retire; pending input,
  instructions and the recent tail never do, and a call still outstanding
  may. Summary requests, and an optional `EvidenceRanker`'s selection of
  groups to keep verbatim, are `model` entries with a `purpose`, so they
  consume no input, and a selection is audited before it is sent. A valid
  summary that shrinks the request lands with a `checkpoint:<n>` entry, and
  from then on the model sees the instructions, the newest summary, the kept
  evidence and everything after it; a late result whose request retired is
  shown as evidence. Summaries that are empty, ask for tools, pass the budget
  or do not shrink the request are rejected in the audit. A summary's end
  entry retains its reported usage, native evidence and any failed stream's
  partial output. An incomplete summary never becomes a checkpoint. A failed
  summary changes nothing, and context that cannot be made to fit blocks the
  conversation, with a notice, until new input arrives: nothing is truncated
  or retried by itself. Oversized history compacts in chunks, one summary
  request at a time, each counted against the turn's request limit.

## Reading the log

- `Engine::events` reads a window of a conversation as `Event`s, each a
  `Fact`: input, a reply, a model request's start and end, streamed output,
  a call's start, effects and result, an awaited return and its answer, a
  notice, a status, a control, a checkpoint, an acknowledgement, a workflow
  phase or outcome. An entry the engine did not write, or cannot read, is
  `Fact::Other`. Every type serializes, so a binding hands events to another
  language as plain data. `Event::read` decodes one stored entry, for a host
  that reads its log store directly.
- `Engine::transcript` folds the events into turns, each opened by input and
  ended with a `Cause`; model requests with their streamed text and usage;
  calls with their results and effects; and awaited returns.
  `Transcript::consumed` is the input the conversation's own requests
  covered or a host acknowledged. `Engine::status` is the newest status, and
  `Engine::follow` yields the events of the conversations it follows as they
  land.
- The engine schedules from the same decoder. The request, call and pending
  types the reads expose (`RequestStart`, `RequestEnd`, `CallStart`,
  `Awaiting`) are the bodies it writes, and a host announces the returns a
  conversation awaits with `Awaiting` too (`Engine::expect`,
  `Delivery::expected`).

## Sub-agents

Each root, phase or delegated conversation has an `Agent`. Its immutable `AgentConfig`
holds the definition and explicit choices. Return addresses, call identity,
workflow attempts, owners and message targets belong to the agent. A phase
supplies one config, an assignment and a reuse policy. The host registers the engine's control tools
under names and descriptions it chooses: `SpawnTool`, `DelegateTool`,
`CompleteTool`, `AskTool`, `MessageTool`; each offers its argument schema.

- Spawning (the tool, or `Engine::spawn`) runs the host's `authorize_spawn`,
  narrows the tools to what the caller may use, and checks the limits in
  `Settings`: depth (`max_depth`, a chat's children at depth zero), pending or
  running children (`max_children`), and the caller's delegation budget. The
  child, its assignment and the caller's `pending:<child>` land with the
  call's result; the call is answered at once with the handle. `Engine::spawn`
  under the id of an agent that completed or failed binds it again for a new
  term, as a workflow revisit does, awaited as `pending:<child>#<term>`.
- `DelegateTool` hands a task to one of the delegates the caller's
  configuration names. The child gets the delegate's own definition, and the
  same limits apply.
- One count, what a conversation's children took, decides what is left of its
  budget and is what `Engine::agent` reports as spent. A spawned child or a
  run takes the budget it was granted and gives it back when it ends. A task
  handed to a delegate takes one more than its grant and keeps it, since the
  budget says how many tasks may be handed out.
- A child ends with one `status:end` entry, and `return:<child>` tells the
  conversation it returns to how it ended, answering its pending entry and
  waking it. A text-mode agent completes when its turn ends in a text reply
  with nothing outstanding. An explicit-mode agent completes through the
  completion tool, whose argument `Host::validate_result` checks; a rejection
  is a failure the agent repairs. A phase root agent or one-shot agent that
  ends in prose gets a repair continuation; other explicit agents stay open.
- Asking the operator records the question as the call's terminal result and
  a `needs_input` status, unless asynchronous returns are pending. An agent
  that serves a workflow phase also records an `asked` phase step in its
  run's ledger, so the run's events show which agent waits. Operator
  input through `Engine::send`, `deliver` or `answer` reaches a live
  conversation agent or a one-shot agent waiting for an answer.
  `Host::accepts_input` can restrict this further. A workflow takes steering.
- A host can supply the agent term it authorized and a `PhaseTarget` with
  the chat, run, attempt ID and steering epoch used to produce the input.
  Syzygy checks the receiver, active attempt and executor against the log.
  The input and any announced returns land together at the checked positions.
  A concurrent change causes a fresh decision for the same target.
- Model, summary, evidence and tool claims use the same phase checks.
  A completed attempt cannot issue new work while its agents await cleanup.
  Already claimed work can finish.
- `Engine::cancel_tree` cancels a conversation and its descendants and answers
  each pending entry awaiting them. A turn that finds its agent cancelled
  cancels the descendants again, for a child whose creation landed after the
  cancel. `Engine::message_agent` delivers an agent message
  (`agent-message:<digest>`) within FCA's rules: declared targets, the same
  parent and phase attempt, the same phase owner for participants, a current
  attempt and steering epoch.
- `subtree_order` supplies the parent-first order for listing a tree. Deletion
  reverses this order so a partial deletion leaves descendants discoverable.
- `Engine::agent` reconstructs identity, configuration, lifecycle, relationships
  and delegation spending from the log. `Engine::tree_entry` and
  `Engine::agents` add hierarchy information and input admission. Each
  participant is an agent or a workflow ledger. For agents, read the display
  name from `config.spec().name`, allowance from `config.tool_allowance()`
  and limit from `config.delegation_budget()`.
  An agent is pending until a turn works on it, even one that could make no
  request yet.
- `Engine::end_agent` ends an agent completed or failed for a host, telling
  the conversation it returns to and cancelling its open descendants.

## Workflows

A workflow run is a child conversation used as a ledger; its turn is a graph
driver instead of a model. `Host::workflow` returns registered `Definition`s:
agent phases (`conversation` or `one_shot`, with role, tools, prompt and
completion contract), deterministic phases and terminal phases with an
outcome, named routes `{phase: {route: [destinations]}}` to input ports, and
the initial phase. The `workflows` crate validates the topology and replays
accepted completions into the frontier. A definition's `Extension` is where
FCA's framework plugs in: `validate_launch`, `state`, `seed`, `participants`,
`execute`, `validate`, `report` and `outcome`.

- `LaunchTool` or `Engine::launch` creates the run with its `launch` entry
  and the caller's `pending:<run>`, under the same limits as a spawn.
- Each driver pass folds the ledger, so recovery after a restart is folding
  it again. It enters each frontier phase once per attempt (`phase` entries
  `entered`, `invoked`, `completed`): an agent phase spawns its root agent
  (`<run>:<phase>:<attempt>`) and any participants as children of the run;
  the seed may shape the assignment and add messages the agent reads before
  it. A seed the extension refuses fails the run with its reason, and the
  attempt's root agent is recorded failed, from the phase's own prompt, so
  the attempt shows. An agent phase that reuses its agent binds the root agent of its
  earlier attempt again on a revisit, continuing that conversation: a new
  `spec:<term>` and a `reopened` status open the agent's next term, whose end
  (`status:end:<term>`) and pending handle (`<agent>#<term>`) are its own.
  A deterministic phase records `invoked` before `Extension::execute` and
  `completed` after. An invocation without a completion is an unknown outcome
  that blocks the run and never runs again, unless the phase is replay-safe.
- `PhaseCompleteTool` completes a phase from its root agent only: the attempt
  must be current and the completion derived under the run's newest steering
  epoch; the extension, the required fields and the routes check it. It lands
  with the agent's end in one append conditioned on the ledger;
  `Engine::complete_phase` does the same for a host. A terminal
  phase writes `finished`, ends the run and delivers its outcome to the
  caller in one append. The outcome hook can supply the typed delivery.
  A phase agent that ends unfinished fails the run. Every phase participant
  must still match the run's registered version and current binding before
  dispatch. Phase entry checks all proposed children together.
- Controls: `start_workflow`, `stop_workflow` (no new phase is entered until
  it starts again), `Engine::cancel_tree`, `fail_workflow` and
  `steer_workflow`, which records the next epoch and delivers the steering
  message to the active phase agents as operator input, cancelling nothing
  already submitted. `Engine::deliver_and_steer` commits an operator input
  and the selected runs' epoch changes and deliveries together. A directive
  received during deterministic work follows the run to the next agent.
  `Engine::run` is the run's view (state, active phases,
  epoch, steering ids, job handles, and the graph frontier with each
  position's attempt id, history, source and inputs) and `Engine::run_events`
  its ledger, each entry's position its cursor.

## Jobs

A job is work a conversation hands off and hears back from later, such as a
study a workflow run submits to an outside service or a command left running
in the background. `Engine::submit` records it in the conversation that owns
it (a `job` entry: id, kind and the host's detail); `Engine::start_job` and
`Engine::finish_job` record its start and its end (`job.started`,
`job.finished`, which answers the submission). A job id is unique in its
workspace: submitting the same job again joins the first, and other work under
its id is refused. A success is final; a failed job can end again when the
real outcome arrives later, and its newest end stands. `Engine::job` and
`Engine::jobs` fold the entries into a `Tracked` job (state, start, newest
end), and the typed reads show each step as `job_submitted`, `job_started` or
`job_finished`. The engine knows nothing of what a job does, and ending a job
delivers nothing: a conversation that waits for it awaits its id as a return,
which the host answers. `Engine::finish_job_with` adds a tool's notice in the
same append, which wakes a conversation that awaits nothing, as when a command
it left running ends. Such news never lifts a retry's wait or a block.
`Engine::woken` tells a host that a conversation has input nobody typed and
could run now, so the host starts one that is idle.

## Deleting conversations

`Engine::mark_deleted` records that a tree is deleted and cancels its work:
from then on its root reads as deleted (`Engine::chat` does not find it,
`Engine::chats` leaves it out) and its id cannot be used again. The record
(`Deleted`: the root's id, kind, metadata and a chat's last attributes) lives
in the workspace's `syzygy:deleted` conversation and outlives the tree;
`Engine::deleted` and `Engine::deletions` read it. The entries stay until
`Engine::delete` removes them, so a host can first clean up what it keeps
outside the log. `Engine::delete` marks the tree deleted if it is not yet,
then removes it; it returns a conflict if a turn is busy or the tree changes,
and deleting a tree already removed does nothing. Once all holds are acquired
and live, removal proceeds from descendants to root so an interrupted removal
can resume from the same root.

## Stored files

Messages and tool results carry parts after their text: images, documents
such as PDFs, and file parts that refer to a stored file by the SHA-256 of
its bytes, its media type, size and name. `Engine::with_files` gives the
engine a `FileStore` beside the log. A host keeps uploads and scanning to
itself; once a file is ready it stores the bytes with `Engine::store_file`
and sends the returned reference with `Engine::send_parts`. Images and
documents a tool returns are stored the same way, so the log keeps
references, never bytes; without a store they stay inline. An entry that
refers to a file carries its `FILE_KEY` metadata key, `file:<sha256>`:
messages and results that carry it do, and a host's own entries can, to keep
a file it holds, such as an upload not yet sent. A file is kept while any
entry in its workspace carries its key: removing a tree forgets each file
its entries referred to once no entry left in the workspace does, and
`Engine::forget_files` forgets files a host stored but never recorded. A
removal interrupted before that leaves its files stored.

Each model request gets `RequestOptions::files`, through which its provider
reads the bytes and remembers the id its own file store gave a file it
uploaded, so the file is not sent again with every request. A request's
estimate counts an image as `IMAGE_TOKENS`, a text document as a third of
its bytes and any other document as a tenth.

## Files

- `src/entries.rs` lists every entry kind, id and body.
- `src/read.rs` exposes typed events. `src/read/` decodes entries, folds
  transcripts and follows conversations. `Engine::chat_summaries` returns
  each chat's latest workspace and first operator text. Use
  `RequestUsage::conversations` to find conversations with local requests
  before loading their usage history.
- `src/state.rs` derives pending input, outstanding calls and returns, and
  whether a conversation is runnable, waiting, scheduled or blocked.
- `src/context.rs` assembles visible messages from the newest checkpoint.
  `src/context/projection.rs` checks replay destinations and prepares plain
  evidence for summaries, ranking and incomplete calls. Hosts that read
  unannotated assignment calls implement `Host::legacy_assignment`.
  `src/context/measurement.rs` computes request digests and estimates costs.
- `src/compaction.rs` holds the context policy, usage notices, checkpoints,
  summary requests and their checks, the compact tool and the evidence
  ranker port, and FCA's pure retiring and evidence rules.
- `src/tools.rs` registers handlers and `src/tools/execution.rs` runs calls.
  `src/model.rs` coordinates the stream and outcome modules in `src/model/`.
  `src/turn.rs` drives the turn through the agent completion hook.
  `src/turn/journal.rs` handles held appends and concurrent writers.
  `src/turn/recovery.rs` settles interrupted requests and calls.
- `src/admission.rs` checks input and active phase membership, and captures
  the log positions to check again when delivery or work is committed.
- `src/conversations.rs` creates, reads and controls conversations.
  `src/conversations/` handles delivery and deletion records.
- `src/jobs.rs` submits, starts, ends and reads jobs.
- `src/files.rs` stores files, stores the images and documents tools
  return, gives requests their files and forgets files nothing refers to.
- [The agent engine](src/agents/) runs sub-agents, handles messages and cancellation,
  and provides control tools. Hosts supply the agent definitions.
- `src/workflows/` holds workflow runs: `definitions.rs` what a host declares,
  `ledger.rs` the fold of a run's entries and its views, `launch.rs` launches,
  `driver.rs` the planner, phase entry and completion, and the start, stop and
  finish controls, `steering.rs` steering, and `tools.rs` the launch and phase
  completion tools.
- `src/worker.rs` runs turns as work arrives.
- `tests/` runs the engine on `MemoryLog` with a scripted provider and test
  tools (`tests/control` registers the control tools and a test workflow
  extension), and a few scenarios on PostgreSQL in the test database that
  `scripts/postgres.ps1` starts. `tests/compaction.rs` counts one token per
  `~`, so its budgets are exact.

## Branching

Use `relationship()` for typed parentage. `tree` follows ownership and linked
forks for display and cascading deletion. `execution_tree` follows ownership
for cancellation, routing and accounting. Only local entries can trigger work.
`checkpoint` and `fork` borrow a visible prefix through a completed turn or
the text of a saved progress update. The update's tool requests and any
later results stay in the source conversation.
`durable_checkpoint` copies an isolated workspace plus host bytes for
`restore` into an empty store. See [the contract](../../../../docs/branching.md).
