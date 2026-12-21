# Syzygy

Syzygy is a Rust coding harness and an embeddable agent runtime. The terminal
app keeps chats in PostgreSQL and supports ChatGPT subscriptions as well as
Anthropic and OpenRouter API keys. FCA embeds the same runtime and supplies its
application persistence.

## Start the database

Syzygy keeps chats in its own PostgreSQL database. With Docker running, start
the container from PowerShell:

```text
./scripts/postgres.ps1
```

It runs PostgreSQL 17 on loopback port 5434 and keeps its data in a named
volume. The first run generates a password and saves the connection URLs in the
git-ignored `.env` file. Each run sets `SYZYGY_DATABASE_URL` for the app and
`SYZYGY_TEST_DATABASE_URL` for the tests in the current session. The app reads
`SYZYGY_DATABASE_URL`; connections do not use TLS, so point it only at a
loopback or otherwise trusted server.

## Open the desktop app

The GPUI desktop app groups saved chats by workspace and uses the same
history, agent profiles, and provider sign-ins as the terminal. The workspace
you open appears first.

```text
cargo run --locked -p syzygy --features desktop -- ui --workspace .
```

On Windows, run `./scripts/install-desktop.ps1` after database setup to
install Syzygy in your user Programs folder. You can pin the Start menu entry
to the taskbar. The installed app opens this checkout without a terminal.
It uses `SYZYGY_DATABASE_URL` if set, otherwise it reads the checkout's
`.env` and starts Docker Desktop and the existing local PostgreSQL container
if needed. Close the installed app and rerun the installer to update it
after a code change or moving the checkout.

For a first chat without an agent catalog, sign in with `syzygy login`.
Both `ui` and `chat` then use the first model listed by `syzygy models`.
Use `--agent NAME` to select a configured agent, or pass an ad hoc model such
as `--provider claude --model claude-opus-5-5`. To open a specific conversation,
pass `--chat ID`. To install the desktop command, run
`cargo install --locked --path src/app --features desktop`.

Click **Open workspace** to choose another folder. Hover over a workspace
and click the compose icon to start a chat or return to its unsent draft.
The **…** menu opens the folder or copies its path. Click the folder name
or its chevron to collapse or expand its chats. Use the title bar's **Back** and **Forward** arrows to
revisit chats, drafts, and subagents across workspaces.

Drag the sidebar's right edge to resize it. Pull it toward the left edge of
the window to collapse it, then drag the slim grip to the right to reopen it.

A chat's chevron reveals its subagents, initially collapsed.
Select a subagent to read its assignment and replies, then use **Parent chat**
to go back.

Hover over the ring to the right of the agent selector to see the estimated
next request, including the current draft. A dashed ring means the model's
context limit is unknown. The meter uses the last reported input count when available
and estimates the breakdown locally from the system prompt, tool schemas,
messages, calls and results. Other input accounts for any excess the provider
reported. Window percentages use the local tokenizer's model estimates and
are omitted for unknown models.

A chat that no longer fits its model is summarized and continues. Use
`syzygy configure CHAT --compaction off` to stop that, or `on` for a chat
created before this was the default.

Choose a configured agent below the input on the right before sending the
first message. Saved chats keep their original provider and model.

While a turn runs, its prompt, assistant text, and tool activity stay visible.
On completion the turn folds to its final reply. Use the copy icon beside
**Show work** to copy the entire reply as Markdown. **Show work** reopens the
prompt, tool arguments, and results in order. Each tick beside the left sidebar
represents one turn. Hover to preview its prompt and reply, then click to jump.
You can also tab to the ticks, browse with the arrow keys, and press Enter to jump.
Enter sends the message and Shift+Enter adds a line. Ctrl+Enter (Cmd+Enter
on macOS) also sends. Workspace edits and commands show an approval preview
in the conversation. Reasoning streams beside the answer while the model works.

The input starts at one line and grows up to six lines. During a reply the
send arrow becomes a stop square. Press it to end the turn and keep the text
streamed so far. Sending a message with Enter during a turn steers it.
The model's reply in progress ends at its
next boundary, and the turn goes on with the new message. A temporary provider
failure is retried automatically, first within seconds and then after longer
waits, and the composer shows the wait. A curved arrow resumes a turn the app
paused or a provider failure interrupted.

## Run the coding app

```text
cargo install --locked --path src/app
syzygy login
syzygy models
syzygy chat --model MODEL_SLUG --workspace .
```

Open the link from `syzygy login` in your browser, then pick a slug from
`syzygy models`. The terminal prints a chat ID. Use `syzygy list`, `syzygy show ID`,
and `syzygy resume ID` to return to it. Enter `/quit` to leave an interactive
chat. Workspace reads are available automatically. Edits show an exact
replacement preview. Edits and commands require approval in an interactive
terminal. Approved commands run with the current OS user's permissions.

To use Claude, set `ANTHROPIC_API_KEY` to an API key from the
[Claude Console](https://platform.claude.com) and start a chat.

```text
syzygy chat --provider claude --model claude-opus-5-5 --workspace .
```

Syzygy calls the Messages API directly. The key belongs to the chat: resume it
with the same key. The [adapter documentation](src/runtime/adapters/anthropic-messages/README.md)
describes the requests and the comparison with Claude Code's.

The default data directory is `~/.syzygy`. Set `SYZYGY_HOME` to use another
private directory. It contains the optional agent catalog and a separately locked
ChatGPT account grant; chats live in the database. Windows protects the grant with current-user DPAPI. Unix uses
an owner-only directory and file. `syzygy logout` forgets the ChatGPT grant.

## Configure agents

Save agent descriptions in `SYZYGY_HOME/agents.json` or pass
`--config PATH`. In this example the primary agent uses a ChatGPT subscription
and the research agent uses OpenRouter. The coding agent uses Claude.

```json
{
  "agents": {
    "primary": {"provider": "chatgpt", "model": "gpt-5.4", "reasoning_effort": "medium"},
    "coding": {"provider": "claude", "model": "claude-opus-5-5", "reasoning_effort": "high"},
    "research": {"provider": "openrouter", "model": "deepseek/deepseek-v4.1-flash"}
  }
}
```

Use model slugs available to your account. Start the selected agent with
`syzygy chat --agent research --workspace .`. Both `--agent` and `--config`
require a readable catalog. With a catalog, the primary agent's profile is
the default for chats without `--agent` and for unlisted agents. OpenRouter
profiles read `OPENROUTER_API_KEY` from the environment. A new chat records its provider,
model, and workspace. A resumed chat checks its original subscription account or
OpenRouter key before executing pending work. After rotating an OpenRouter key,
start a new chat.

If the app stops in the middle of a turn, the chat's next run records the
model reply or tool call it cut off as interrupted and never repeats it. The
model sees that the call's outcome is unknown and checks its effects before
trying again. Send a message to continue the chat.

## Embed the runtime

The terminal app lives in `src/app/`. The coding agent it runs lives in
[`src/agent/`](src/agent/). It uses the catalog's default harness unless you explicitly choose one. Claude,
GPT, DeepSeek and unknown families default to Claude Code, Codex, DSH and
Plain respectively. An agent can supply its own instructions with any harness.

| Location | Responsibility |
| --- | --- |
| [src/agent](src/agent/) and [src/app](src/app/) | Coding agent definition, installed provider rows, account access and UI |
| [src/harness](src/harness/) | Coding profiles, variants and shared tool implementations |
| [src/harness/plain](src/harness/plain/) | Plain profile, host grants and summary instructions |
| [engine/configuration](src/runtime/core/engine/src/configuration/) | Agent settings, validation, composition and log folding |
| [contracts/model](src/runtime/core/contracts/src/model/) | Provider model rows, support, codec and transport boundary |
| [adapters](src/runtime/adapters/) | Wire formats, shared HTTP delivery and PostgreSQL storage |
| [bindings/python](src/bindings/python/) | PyO3 configuration and provider projection |

The workflow callback contract supports Rust callables and local executable
commands. See the [runtime documentation](src/runtime/core/README.md) for the JSON
protocol, invocation retention, and timeout behavior.

Create an immutable definition with `runtime::engine::configuration::AgentSpec`.
Call `default_config()`, select parameters and pass the result and workspace
facts to `Engine::create_configured`. Use `configuration_at` to inspect
a historical resolution. Changes require the expected log position and
operator authority. The CLI accepts `--harness` and `--permissions`.
`Host::resources` supplies the actor, grants, registries, policy and facts.
The compiler resolves a `ProviderSpec` model row, including its `Support`
and wire format. The engine selects a transport by the full `ProviderBinding`.
The wire codec renders a `Prepared` request and reads the response as checked
frames. The transport owns authentication and delivery. Failures carry a
kind that says whether to retry, sign in again, or give up. Dropping a stream
cancels the request. `runtime::storage::Log` is the append-only log every
runtime record lives in: each conversation is a log of entries that never
change, created by its first entry with an optional parent and string
metadata, and state is read back with queries such as the entries nothing has
answered yet. `runtime::engine` keeps chats, sub-agents and workflow runs as
conversations on that log and runs their turns: operator input that steers a
running reply, tool calls with asynchronous results, durable streamed output,
provider retries and continuations, and recovery of turns that a stopped
process cut off. Hosts supply a `Log` and an engine `Host` with the authorized sessions,
tool catalog and policy. A `Worker` or the host's own loop runs turns.
The engine resolves the recorded configuration at a request boundary.
Changes to facts are separate from changes to model, harness or tool versions.
Rendered blocks and schemas stay in the prepared request. Version fingerprints
allow recovery to reject a changed handler declaration. The app drives its chats' turns while a terminal or window has them
open.
Features `responses`, `anthropic`, and `openrouter` expose their provider crates
through `runtime::responses`, `runtime::anthropic`, and `runtime::openrouter`.
The `postgres` feature exposes `runtime::postgres::PostgresLog`, the log in
PostgreSQL.
`runtime::storage::MemoryLog` keeps a log in memory for tests and short-lived
hosts.

Run the workspace checks from this repository root, after starting the database.
The tests use `SYZYGY_TEST_DATABASE_URL`, or read it from `.env`, and each one
works in a schema of its own.

```text
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
```

Initial source copied from FCA commit `36212e98`.
