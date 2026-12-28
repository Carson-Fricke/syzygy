# OpenAI Responses adapter

The CLI and desktop expose two providers with one Responses codec.
`ChatGpt::new()` uses the public API. Use
`ChatGpt::for_backend(Backend::Codex)` for the
[Codex backend](https://github.com/openai/codex/blob/rust-v0.180.0-alpha.5/codex-rs/model-provider-info/src/lib.rs#L455-L468).

| Provider | Base URL | Catalog |
| --- | --- | --- |
| `chatgpt` | `https://api.openai.com/v1` | `GET /models` |
| `codex` | `https://chatgpt.com/backend-api/codex` | `GET /models?client_version=0.180.0-alpha.5` |

The `codex` provider opens a WebSocket at `/responses` and prewarms it
with `generate: false`. `ResponsesProvider::for_chat` lets the app reopen a
connection for the same backend, account, chat and model. A store keeps up
to eight recent clients. A rotated bearer requires a new handshake and a
socket idle for four minutes expires. On a completed response the transport
keeps the response ID and a digest of the acknowledged prefix.
A matching prefix and request settings permit an incremental
`response.create`. Edits, permission changes and compaction force a full
request. Restarting always rebuilds the conversation from the journal.

If WebSockets are unavailable, Codex uses `POST /responses` with SSE and
compresses large request bodies with zstd. After an uncertain generation
write, only the engine can authorize another attempt. The next attempt uses
the full history over HTTP. The `chatgpt` provider always uses HTTP.
Only Codex sends the workspace header. Both reject mismatched credentials,
disable redirects and keep requests on the selected backend.
Enable the `responses` feature to use `runtime::responses`.

## Accounts

To link the local Codex CLI account, run `syzygy login codex`. This requires
a Codex CLI on PATH with a ChatGPT login. The command validates the model
list before saving the connection. The protected `codex.link` stores the
executable path, Codex home and a hash identifying the user and workspace.
The CLI manages its own login. Syzygy uses the local App Server account
protocol over stdio to authorize requests, then sends model traffic itself.
Syzygy never submits agent turns to the CLI. A store and its clones share
one local account process. Each request
reads a fresh grant and checks the account before and after the read. The
process shuts down after two idle minutes, on failure or unlinking, or
when the last store handle drops. It is replaced after five minutes, or as
soon as `auth.json` in the Codex home changes, so a sign-out or account
switch in the CLI takes effect here. The adapter rejects changes in
account, workspace or required backend origin. Remove the link with
`syzygy logout codex`. This leaves any separate Syzygy grant intact.

The default `syzygy login chatgpt` browser flow uses the
[Sign in with ChatGPT resource audience](https://developers.openai.com/siwc/token-sharing-open-source/token-reference)
`https://api.openai.com/v1`. This grant is used only for `chatgpt`.
`syzygy logout chatgpt` forgets the grant and preserves the Codex link.
`AccountStore::scope_for` reads just the selected identity for offline replay.

- `ChatGpt::sign_in` starts a loopback listener and gives the host an authorization URL
  to open in the system browser. It validates the PKCE exchange, the signed OpenAI
  identity, and the plan-usage grant before returning a `Session`.
- `AccountStore` keeps one protected local account registration and serializes
  sign-in and token refresh. Hosts with an existing credential store can supply
  a stable `HostId` and atomically replace the serialized `Session` under a lock.
- Construct a `ResponsesProvider` with a client, the `AccountStore`, a model
  and request options. It implements the shared provider contract, so hosts
  drive it like any other provider: return it as a conversation's model from
  a `runtime::engine::Host`, or pull its frames directly. Each
  request refreshes the stored grant when needed and checks that the signed-in
  account still matches the provider's `connection()`. Native output,
  including encrypted reasoning, stays attached to the reply for replay on the
  same verified account and model.
- A host with its own durable turn coordinator pulls frames from
  `Transport::request`. To audit a request before it is sent, `request_body`
  renders the exact bytes the provider sends, without credentials or network
  access. Dropping the stream closes the response. The final reply
  is a candidate for admission against that host's current snapshot, and
  deltas can be displayed while the response is in progress. Failures carry a
  kind and any `Retry-After` delay, so the host can decide whether to retry.
- `catalog` holds what the pinned Codex release (rust-v0.179.0) says of each
  model: context windows, reasoning levels, Fast mode and media. An account's
  own list overrides it field by field, and `catalog::listed` answers when that
  list is out of reach. The levels `ultra` and `persistent` are left out: they
  also change how Codex itself works.
- `RequestOptions::fast` asks for the `priority` service tier.
  The adapter encodes the selected level in `reasoning.effort`.
  For older saved conversations, the latest recorded effort takes precedence
  over the opening level. `Settings::prompt_cache_key` names the conversation.
- `Settings::codex` selects standard Responses declarations. Tools stay in the
  request's `tools` list. The app uses this for `chatgpt`. For `codex`,
  the `Settings::app_server` encoder places
  code-mode declarations in a developer `additional_tools` item with
  `reasoning.context` set to `all_turns`. It projects trusted agent routes
  to `agent_message` and preserves opaque task arguments separately from
  the text header. Both disable parallel tool calls for `functions.exec`.
  Hosted web search is emitted only when granted. A standalone search
  uses streaming HTTP on the same Codex Responses endpoint. This keeps
  the chat's open WebSocket and its continuation state separate from the
  search request's tool list.
- User input and a tool's result carry their parts in order: text as
  `input_text`, an image as `input_image` and a PDF as `input_file`, each
  inline as a data URL, a text document as its text, and any other file as
  a note naming it. ChatGPT plans have no file store, so nothing is
  uploaded. Text-only results normally use one string. Results from
  `functions.exec` and `functions.wait` preserve separate ordered items.
  Structured data is its JSON text. Call output has no
  failure flag, so a failed call says so in its text.
- The adapter accepts a missing HTTP `Content-Type` only when the first decoded
  SSE event is `response.created` with a response ID. It rejects explicitly
  incompatible media types and requires `response.completed` for a reply.
  When that event omits output or returns an empty array, the adapter
  uses the completed items in index order. Missing or duplicate indices
  and conflicting tool calls fail the request.
- Incomplete responses caused by an output limit or content filter return
  `ErrorKind::Truncated` or `ErrorKind::Filtered`. A refusal in a completed
  assistant message remains ordinary text. Both replies and failures expose
  reported token counts through `usage`, including cache and reasoning counts.

## Local example

Use the directory where you signed in with `syzygy login chatgpt`, typically `~/.syzygy`. The example
offers the separate browser flow if that directory has no account.

```text
cargo run -p syzygy-plain --example chatgpt -- <account-directory> --models
cargo run -p syzygy-plain --example chatgpt -- <account-directory> <model-slug> "Use the research tool to check trial-7."
```

The model list depends on the selected account and workspace.

Tools go in their namespace as a `namespace` tool, except top-level tools, the
unnamed namespace's, which go by their own names as Codex sends its native
tools; a free-form tool keeps its format, such as a Lark grammar.

## Wire verification

The current [profile captures](../../../definitions/harness/tests/fixtures/PROVENANCE.md)
cover opening requests, script results, worker messages and compaction.
The older adapter fixture independently checks transport replay across a restart.

`tests/capture_codex.py` starts the pinned Codex App Server with a loopback
Responses endpoint and synthetic credentials. It records the model, core HTTP
options, namespaced tool schema, ordered user and replay items, and text deltas.
The fixture drops generated result item IDs and null optional reasoning content.
Syzygy's loopback test checks both outgoing requests against that fixture and
consumes the same SSE sequence. It runs the exchange through the conversation
engine, with a restart before the second request, which the new host rebuilds
from the log alone. Separate cases exercise custom and parallel
results, OAuth renewal and validation, and interrupted, failed, and cancelled
streams.

```text
python src/runtime/adapters/openai-responses/tests/capture_codex.py src/runtime/adapters/openai-responses/tests/codex_wire.json
cargo test --locked -p syzygy-adapter-openai-responses
```

The ignored `perf_probe` tests use a loopback WebSocket and a temporary
stdio fixture compiled with the local Rust toolchain. They measure a
1,000-item continuation and the number of process launches for 20 grants.

```text
cargo test --locked --offline -p syzygy-adapter-openai-responses --lib perf_probe -- --ignored --nocapture --test-threads=1
```

The reference uses a [custom App Server provider](https://developers.openai.com/siwc/token-sharing-open-source/codex-app-server)
on loopback. Synthetic tests check the native paths, account isolation and
authorization failures separately. To verify a linked account, set
`SYZYGY_LIVE_CODEX_MODEL` to an available model and run the following test.
It requests the catalog, sends a short synthetic prompt using plan usage
and reports the transport that completed the request. It sends no project
content or conversation history.

```text
cargo test --locked -p syzygy-adapter-openai-responses --lib tests::live_codex_backend -- --exact --ignored --nocapture
```
