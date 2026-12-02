# Conversation runtime

`Timeline` drives one active turn per chat over the runtime's `Log`. A host
supplies the log, a model `Provider`, and a `TurnHost` that executes tools,
receives streamed output, and can stop the turn. Each chat is a conversation
in the log's `WORKSPACE`, or in the workspace `Timeline::in_workspace` names.
Its first item also writes the entry that creates the conversation, so items
start at position 2. The log holds the conversation's messages, defined in the
shared contracts, and two engine events: the chat's binding and each tool
claim. Every write names the last entry the engine read, so it fails cleanly
with `Conflict` if another session wrote to the chat in between.

Use `bind` to associate a chat with its workspace and provider settings. Use a
stable input ID with `start`. The operator's message is itself the durable work
record. Retrying the same input joins its original entry. A reused ID with
different text fails.

`run` streams each model step from the provider and accepts only a completed
reply after checking its tool IDs against the full conversation. For each tool,
it first commits a claim, asks the host to execute it, then records the result
as an incoming message that names the call it answers. Known denials and
handled errors are ordinary tool outputs. A process interruption, an executor
error, or a claim whose commit outcome is unknown leaves the claim visible, and
the call never runs again. Reconcile the external operation and pass the
established outcome to `resolve` before continuing.

A transient provider failure is retried under the session recovery policy, after
any delay the provider asked for. The host is told before each retry, and output
from the failed attempt is superseded. Any other provider failure ends `run`
with the turn still runnable.

When the host asks to stop, the turn ends at the next frame or step boundary.
An interrupted outgoing message records the text streamed so far, which later
steps see as a plain assistant message. Calls that had not started are settled
as not run. To steer a turn, stop it and `start` the new input.

`records` pages forward from the last observed sequence. Streamed provider
deltas are provisional until the provider has completed and its reply has been
accepted.
