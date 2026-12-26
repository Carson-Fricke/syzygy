# Anthropic Messages adapter

`syzygy-adapter-anthropic-messages` implements the Syzygy conversation provider
over the streaming [Messages API](https://platform.claude.com/docs/en/api/messages),
with an Anthropic API key or a Claude Code subscription. Embedders enable the
runtime's `anthropic` feature and construct `runtime::anthropic::Claude::new`
with a key or `Claude::subscription` with a stored Claude Code sign-in, a model
ID such as `claude-opus-5-5`, and `Settings`. The terminal app reads
`ANTHROPIC_API_KEY` for `provider: "claude"` and, for
`provider: "claude-subscription"`, Syzygy's protected `claude.grant` in
`SYZYGY_HOME`. `syzygy login --provider claude-subscription` imports an existing
Claude Code sign-in (or `CLAUDE_CODE_OAUTH_TOKEN`), or signs in directly, and
writes only Syzygy's grant; Claude Code's files are never written. `syzygy logout
--provider claude-subscription` removes only the grant and leaves Claude Code
signed in.

Requests carry what Claude's own harness sends: adaptive thinking whose
progress updates between tool calls stream as reasoning, the agent's effort
as `output_config.effort`, and the tools as plain JSON schemas. API-key requests
identify themselves as `Syzygy/<version>`, send `anthropic-version: 2026-10-21`,
and opt into four betas: `thinking-display-updates-2026-08-18` for the
progress updates, `context-management-2025-06-27` for the Claude Code profile's
context edits, `mid-conversation-output-config-2026-07-01` for a change of effort
within a conversation, and `thinking-binding-controls-2026-08-01`. The last lets
the default renderer drop a thinking block whose conversation changed, as after a compaction
that keeps recent turns or a harness change, instead of failing. Subscription
requests use Claude Code 2.1.355's bearer token, `?beta=true`,
`anthropic-version: 2023-06-01`, beta list and client identity, and start the
system prompt with its `x-anthropic-billing-header` block. The harness profile
text, tools and fixtures remain the 2.1.347 captures.

`catalog` holds what the documentation says of each model: its context window,
effort levels, fast mode and the tools Anthropic runs. An account's own list adds
the models it can use. `RequestOptions::fast` sends `speed: "fast"`. A change
of effort goes into the conversation where it happened, for models that take
one there, so the cached prompt before it stays valid.

The default Messages renderer collects initial instructions in the system
prompt and wraps later reminders as user text. It uses automatic conversation
caching and asks to drop thinking with an incompatible prefix.

The Claude Code profile places environment and hook notes after the related
user message. It caches the last system prompt block and the newest message
block. For a summary, the latter marker moves back one message to leave the
summary instruction outside the cached prefix. The profile requests adaptive
thinking with display omitted, keeps existing thinking, and omits automatic
caching and block binding. Namespaced tools use the same name mapping across
declaration, dispatch and replay, including the profile's `mcp__` prefix.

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

The Claude Code profile requests `context_management`. In this mode the
adapter orders the local declarations by name and loads deferred tools
on request. A single nonblank text result from a top-level tool usually
becomes a string. Successful Agent and SendMessage results, ToolSearch references,
namespaced tools, media and mixed results keep their content blocks.
This changes only the Messages
representation. Tool permissions and dispatch stay with the host.

Replies can be held to a JSON schema through `output_config.format`, but not to
any JSON object. Free-form custom tools are refused before sending; a
free-form call another model made replays as `{"input": <its text>}`, the
argument such a tool takes when offered as a function.
`ToolChoice::Required` becomes `{"type": "any"}`, which the newest models
refuse; they take `Auto` with a prompt instead.

## Wire comparison

The tests run offline with synthetic responses. They never launch Claude
Code or use an Anthropic account. The comparison covers JSON bodies and
stream handling. API-key requests use Syzygy's endpoint path, authentication,
client identity, API version and beta headers; subscription requests use
Claude Code's bearer authentication and request headers.

- **2.1.333** — A loopback server returns both recorded streams from
  `tests/claude_code_wire.json`. The adapter sends both requests using
  the recorded Sonnet model and an explicit 32,000-token limit. The test
  maps the MCP tool name, wraps the system string in a cached text block,
  and compares the complete bodies, including the replayed thinking
  signature, call arguments and result.
- **2.1.347** runs the app against scripted models. The
  [sanitized fixtures](../../../definitions/harness/tests/fixtures/PROVENANCE.md)
  cover the working prompt, local tool declarations, generation settings,
  environmental messages, scoped instructions, skills, review tools, agent
  exchanges and compaction. The harness also renders the history after each
  of 24 recorded coding calls. A separate test replays the older MCP stream
  using its original tool identifiers through the new profile.

The comparisons report request numbers and JSON paths for missing, extra,
reordered and changed values. Host-specific differences and unsupported
features are listed in the [profile documentation](../../../definitions/harness/README.md#claude-code).

```sh
cargo test --locked -p syzygy-adapter-anthropic-messages --lib
cargo test --locked -p syzygy-harness --test claude_code --test claude_code_profile
cargo test --locked -p syzygy --bin syzygy chats::tests
```
