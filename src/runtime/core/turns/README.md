# Conversation runtime

`Timeline` drives one active turn per chat over an ordered durable event log. A
host supplies a `Store`, a model `Provider`, and a `TurnHost` that executes
tools, receives streamed output, and can stop the turn. Model inputs, replies,
and the provider contract are defined in the shared model contracts. The
runtime's `sqlite` feature exposes a separate local store adapter with
write-ahead logging.

Use `bind` to associate a chat with its workspace and provider settings. Use a
stable input ID with `start`. An input event is itself the durable work record.
Retrying the same input joins its original position. A reused ID with different
text fails. A backend with a separate worker queue must commit both records
together.

`run` streams each model step from the provider and accepts only a completed
reply, against the original cursor, after checking its tool IDs against the full
conversation. For each tool, it first commits a claim, asks the host to execute
it, then records the correlated result. Known denials and handled errors are
ordinary tool outputs. A process interruption or an executor error leaves the
claim visible. On resume, reconcile the external operation using its stable
identity and pass the established outcome to `resolve` before continuing. A
competing worker can also have an active claim.

A transient provider failure is retried under the session recovery policy, after
any delay the provider asked for. The host is told before each retry, and output
from the failed attempt is superseded. Any other provider failure ends `run`
with the turn still runnable.

When the host asks to stop, the turn ends at the next frame or step boundary.
An `Interrupted` event records the text streamed so far, which later steps see
as a plain assistant message. Calls that had not started are settled as not
run. To steer a turn, stop it and `start` the new input.

`events` pages forward from the last observed sequence. Streamed provider deltas
are provisional until the provider has completed and its reply has been accepted.
