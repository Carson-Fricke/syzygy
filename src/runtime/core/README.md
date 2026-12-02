# Runtime

The `runtime` Rust crate exposes the portable workflow graph, callback execution,
inbox, contracts, provider projection, scheduling, tool policy, and storage
policies. The `config` module resolves agent profiles. The
`contracts::model` module defines the provider contract, model messages, and
tool types, with the checks every completed reply passes. The `conversation`
module drives turns over the append-only log that `storage` defines. The `engine`
module keeps chats, sub-agents and workflow runs as conversations on that log
and runs their turns: messages, tool calls with asynchronous results, model
requests with durable output and steering, provider retries and continuations,
and workers that recover turns that died. Sub-agents spawn within depth,
children and budget limits and complete on a text reply or through a checked
completion; workflow runs are ledgers a graph driver moves through the
phases and routes of host-registered definitions. The provider adapters use the model contracts and the shared provider
projection code for replay and streaming.
Enable the `postgres` feature for the PostgreSQL log, `responses` for
ChatGPT subscriptions, `claude-code` for Claude Code subscriptions, and
`openrouter` for OpenRouter. Hosts can select a profile independently for each agent.

## Workflow callbacks

`callbacks::WorkflowCallback` accepts a `CallbackRequest` and returns a JSON
object. An in-process Rust closure can implement it directly. `ProcessCallback`
runs a configured program with an argument vector and a deadline. Use a bundle
directory when the command needs paths relative to its workflow files.

The command reads one UTF-8 JSON document from stdin until EOF. The envelope has
`invocationId`, `operation`, an optional `phaseAttemptId`, and `payload`. The
runtime sets `payload.protocolVersion` to 2. The payload for each operation is
the same data passed to an in-process workflow extension.

Write a single JSON document to stdout with the matching `invocationId` and
either a `result` object or an `error` object with a nonempty `message`. Write
diagnostics to stderr. An `execute` result contains a `completion` object. The
host validates and accepts that proposed transition through its workflow store.
The subprocess adapter bounds reply size to four MiB and waits for successful
exit before accepting the reply.

`JournaledCallback` reserves a durable invocation identity before calling the
command. A retry joins its retained reply when available. A timeout, failed
reply, or mismatched acknowledgement leaves a retained invocation requiring
reconciliation. The callback invocation ID identifies the phase call. A harness
submission inside that call retains its own canonical job ID.

`FileInvocationJournal` gives local hosts durable request claims and terminal
receipts. Replicated hosts can implement `InvocationJournal` using their shared
persistence. File journals should reside in the local application's durable
state directory.
