# OpenAI Responses adapter

`syzygy-adapter-openai-responses` connects a local host to the OpenAI Responses
API using Sign in with ChatGPT. Hosts that import the `runtime` crate can
enable the `responses` feature and use `runtime::responses`.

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
  The public ChatGPT plan endpoint takes the selected reasoning level in
  `reasoning.effort` and rejects `configuration_update` input items.
  For older saved conversations, the latest recorded effort takes precedence
  over the opening level. `Settings::prompt_cache_key` names the conversation.
- Tools always go in the request's `tools` list. Codex sends them to every
  model but gpt-5.5 as an `additional_tools` input item instead, with a header
  it names internal. This adapter does not.
- User input and a tool's result carry their parts in order: text as
  `input_text`, an image as `input_image` and a PDF as `input_file`, each
  inline as a data URL, a text document as its text, and any other file as
  a note naming it. ChatGPT plans have no file store, so nothing is
  uploaded. A tool's result is one string when it holds only text and data.
  Codex does the same, but for a script's result, whose texts it sends as
  separate items. Structured data is its JSON text. Call output has no
  failure flag, so a failed call says so in its text.
- The adapter accepts a missing HTTP `Content-Type` only when the first decoded
  SSE event is `response.created` with a response ID. It rejects explicitly
  incompatible media types and requires `response.completed` for a reply.
- Incomplete responses caused by an output limit or content filter return
  `ErrorKind::Truncated` or `ErrorKind::Filtered`. A refusal in a completed
  assistant message remains ordinary text. Both replies and failures expose
  reported token counts through `usage`, including cache and reasoning counts.

## Local example

Choose a private, writable directory outside the repository. The example keeps
its host ID and protected grant there and signs in on first use.

```text
cargo run -p syzygy-adapter-openai-responses --example chatgpt -- <account-directory> --models
cargo run -p syzygy-adapter-openai-responses --example chatgpt -- <account-directory> <model-slug> "Use the research tool to check trial-7."
```

Open the sign-in URL printed by the example and authorize ChatGPT plan usage.
The model list depends on the account. [OpenAI sign-in and plan usage](https://developers.openai.com/siwc/token-sharing-open-source)

Tools go in their namespace as a `namespace` tool, except top-level tools, the
unnamed namespace's, which go by their own names as Codex sends its native
tools; a free-form tool keeps its format, such as a Lark grammar.

## Wire verification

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

The reference uses Codex's documented [ChatGPT-plan App Server configuration](https://developers.openai.com/siwc/token-sharing-open-source/codex-app-server).
