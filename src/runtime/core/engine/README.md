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

- `src/entries.rs` lists every entry kind, id and body.
- `src/state.rs` derives pending input, outstanding calls and returns, and
  whether a conversation is runnable, waiting, scheduled or blocked.
- `src/context.rs` projects messages for the provider with
  `provider-projection`. Compaction will start it from a checkpoint.
- `src/tools.rs`, `src/model.rs` and `src/turn.rs` run calls, model requests
  and turns; `src/turn.rs` ends each turn where agent completion will hook in.
- `src/conversations.rs` creates, reads, controls and deletes conversations.
- `src/worker.rs` runs turns as work arrives.
- `tests/` runs the engine on `MemoryLog` with a scripted provider and test
  tools, and a few scenarios on PostgreSQL in the test database that
  `scripts/postgres.ps1` starts.
