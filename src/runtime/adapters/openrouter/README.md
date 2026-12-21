# OpenRouter adapter

`syzygy-adapter-openrouter` implements the Syzygy conversation provider over
streaming OpenRouter chat completions, and over DeepSeek's own. `catalog`
describes the models: DeepSeek's from its documentation, OpenRouter's from the
account's list. Construct the provider with a model, an API key, the host's
tool catalog, instructions, and optional reasoning effort. The terminal app
reads the key from `OPENROUTER_API_KEY` or `DEEPSEEK_API_KEY`.

The adapter advertises JSON function tools with names scoped to their original
namespace. It uses the shared SSE and completion assemblers, retains native
reasoning fields for the selected model, and replays settled results in call
order. User input carries its parts in order: text, an image as an
`image_url` and a PDF as a `file`, each inline as a data URL, a text
document as its text, and any other file as a note naming it; input that is
only text stays one string. A tool message takes text alone: structured data
is its JSON text, an image or document is `[attached below]`, and a failed
call says so in its text. The images and documents of a reply's results then
follow its tool messages in one user message.
Truncated streams and incomplete function calls cannot authorize tools.
Free-form custom tools require a provider that supports them; a free-form
call another model made replays as `{"input": <its text>}`. Top-level tools,
the unnamed namespace's, go by their own names.

Only a normal finish can produce a completed reply. The adapter reports a
length limit as `ErrorKind::Truncated` and a content filter as
`ErrorKind::Filtered`, even if the model streamed text or calls first. It
keeps the finish reason and any reported usage in the failure evidence.
Read `usage` on the reply or error for normalized token counts. Hosts no
longer need to interpret `finish_reason` or enable `return_incomplete`.

Native replay is bound to the model and a fingerprint of the API key. The raw key
is used only for HTTP authorization. Use the original key to resume a chat or
start a new chat under a replacement key.

The loopback tests cover the outgoing request, fragmented tool arguments,
opaque reasoning, correlated results, visible text deltas, and interruption.
They also cover how refused requests are classified, including a rate limit's
`Retry-After` delay.
See the [OpenRouter tool protocol](https://openrouter.ai/docs/guides/features/tool-calling)
and [reasoning replay](https://openrouter.ai/docs/guides/best-practices/reasoning-tokens).
