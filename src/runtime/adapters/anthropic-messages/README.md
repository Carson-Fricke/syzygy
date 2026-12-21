# Anthropic Messages adapter

`syzygy-adapter-anthropic-messages` implements the Syzygy conversation provider
over the streaming [Messages API](https://platform.claude.com/docs/en/api/messages)
with an Anthropic API key. Embedders enable the runtime's `anthropic` feature
and construct `runtime::anthropic::Claude` with the key, a model ID such as
`claude-opus-5-5`, and `Settings`. The terminal app reads the key from
`ANTHROPIC_API_KEY`; agents select it with `provider: "claude"`.

Requests carry what Claude's own harness sends: adaptive thinking whose
progress updates between tool calls stream as reasoning, the agent's effort
as `output_config.effort`, and the tools as plain JSON schemas. The adapter
identifies itself as `Syzygy/<version>`, sends `anthropic-version: 2026-10-21`,
and opts into four betas: `thinking-display-updates-2026-08-18` for the
progress updates, `context-management-2025-06-27` for the Claude Code profile's
context edits, `mid-conversation-output-config-2026-07-01` for a change of effort
within a conversation, and `thinking-binding-controls-2026-08-01`. The last lets
every request drop a thinking block whose conversation changed, as after a compaction
that keeps recent turns or a harness change, instead of failing.

`catalog` holds what the documentation says of each model: its context window,
effort levels, fast mode and the tools Anthropic runs. An account's own list adds
the models it can use. `RequestOptions::fast` sends `speed: "fast"`. A change
of effort goes into the conversation where it happened, for models that take
one there, so the cached prompt before it stays valid.

The instructions and the developer messages before the conversation are the
system prompt. A later developer message becomes a `<system-reminder>` text
block in the next user message, after any tool results. The system prompt and
earlier messages therefore never change, which keeps the prompt cache and the
replayed thinking valid. The last system block carries a cache breakpoint and
the request asks for automatic caching of the conversation.

User input and a tool's result carry their parts in order: text blocks, an
image as an `image` block, a PDF or text document as a `document` block (a
text document as its text), structured data as its JSON text, and any other
file as a note naming it. A stored file is uploaded once to the Files API,
to expire after `Settings::file_lifetime` (seven days by default), and
requests refer to it by `file_id` while the upload has at least an hour left;
a file that fails to upload goes inline. With no lifetime set nothing is
uploaded. An audit names a stored file not yet uploaded by its SHA-256 and
never holds its bytes. A tool's result is a `tool_result` block. Blank text
is left out, as the API refuses it, and a failed call carries
`is_error: true`.

A settled reply goes back exactly as Claude sent it, thinking blocks and
signatures included, after the adapter checks that the stored message still
reads as the settled reply. Replay is bound to the model and a digest of the
API key; a host that rotates keys within one organization can name a fixed
`Settings::connection`. A reply with no native evidence, such as a compaction
summary, is sent as its text and calls.

Only a message that ends with `end_turn`, `tool_use` or `stop_sequence` produces
a reply. `max_tokens` and `model_context_window_exceeded` are
`ErrorKind::Truncated`, a refusal is `ErrorKind::Filtered` with its category,
and either keeps the native message and usage as evidence. A refused request
keeps Anthropic's error type, message and request id, and follows its
`x-should-retry` advice. Normalized input tokens include cache reads and
writes. A call to a tool the request did not offer keeps the model's name and
no namespace, so the host can tell the model. Top-level tools, the unnamed
namespace's, go by their own names, as Claude Code's native tools do.

Replies can be held to a JSON schema through `output_config.format`, but not to
any JSON object. Free-form custom tools are refused before sending; a
free-form call another model made replays as `{"input": <its text>}`, the
argument such a tool takes when offered as a function.
`ToolChoice::Required` becomes `{"type": "any"}`, which the newest models
refuse; they take `Auto` with a prompt instead.

## Wire comparison

`tests/claude_code_wire.json` is a capture of Claude Code 2.1.333 calling a
loopback Messages endpoint: two requests and the streams that answered them.
The unit tests replay those streams through the adapter and check that the
next request's messages, tools, thinking display and effort match what
Claude Code sent, with the tool renamed to this adapter's wire name. The
deliberate differences are the API version, the betas, the user agent,
`max_tokens`, the cache breakpoints and the thinking block binding. The
capture script was removed with the former Claude Code adapter; it is in the
repository history before that adapter's removal.

```sh
cargo test -p syzygy-adapter-anthropic-messages
```
