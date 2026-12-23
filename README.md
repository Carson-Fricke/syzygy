# Syzygy

Syzygy is a Rust coding harness and an embeddable agent runtime. The terminal
app keeps chats in PostgreSQL and supports ChatGPT and Claude Code
subscriptions as well as Anthropic, DeepSeek and OpenRouter API keys. FCA embeds
the same runtime and supplies its application persistence.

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
history, agents, and provider sign-ins as the terminal. The workspace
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
as `--provider claude --model claude-opus-5-5` or
`--provider claude-subscription --model claude-opus-5-5`. To open a specific conversation,
pass `--chat ID`. To install the desktop command, run
`cargo install --locked --path src/app --features desktop`.

Click **Open workspace** to choose another folder. Hover over a workspace
and click the compose icon to start a new chat there.
The **â€¦** menu opens the folder or copies its path. Click the folder name
or its chevron to collapse or expand its chats. Use the title bar's **Back** and **Forward** arrows to
revisit chats, drafts, and subagents across workspaces.

Drag the sidebar's right edge to resize it. Pull it toward the left edge of
the window to collapse it, then drag the slim grip to the right to reopen it.

### Work in multiple panes

Click a chat to open it or focus its existing tab. Shift-click to open
another view alongside it. Each tab has its own composer, unsent text,
scroll position and expanded turns. Both views of a chat follow the same
conversation. Sending from either view goes to that chat.

Drag a tab onto another tab to reorder it, into a pane to join its group,
or to an edge to split the pane. Drag a divider to resize. The title bar
offers one, two and three panes. Switching layouts keeps your tabs open.

| Shortcut on Windows and Linux | Action |
| --- | --- |
| Ctrl+K | Find a chat, run or agent |
| Ctrl+N | Start a chat in the focused workspace |
| Ctrl+\ or Ctrl+Shift+\ | Split right or down |
| Ctrl+1, Ctrl+2, Ctrl+3 | Focus the first, second or third pane |
| Ctrl+Tab or Ctrl+Shift+Tab | Cycle tabs within a pane |
| Ctrl+W | Close a view without stopping its work |

Closing a tab with an unsent draft asks for a second close to discard it.
On restart, Syzygy restores the layout and tabs for saved chats from
`desktop-layout.json` in the accounts directory. Unsent text stays in memory.

Workflow runs appear inside the launching chat and in the sidebar. Choose
**Open run** to inspect the run in its own tab. Select a phase to follow
**Latest** or pin an attempt. Check the destination below the composer.
Pinned and finished attempts send follow-ups to the parent chat. If the
destination changes while you type, confirm it before sending.

### Navigate a chat tree

A chat's chevron reveals its runs, subagents and forks. Select an interactive
delegate to steer it while it works. Choose **Fork** at a completed turn
to continue independently in the same workspace. Running delegates still
report only to the original. **Archive** hides a branch and **Show archived**
lets you restore it. Deleting a chat removes all its linked descendants.

See [branching and checkpoint lifetimes](docs/branching.md) and
[paired harness evaluations](docs/evals/README.md).

Hover over the ring to the right of the agent selector to see the estimated
next request, including the current draft. A dashed ring means the model's
context window is unknown. The meter uses the last reported input count when available
and estimates the breakdown locally from the system prompt, tool schemas,
messages, calls and results. Other input accounts for any excess the provider
reported. The window is the one chosen for the chat, or the model's own.

A chat that no longer fits its model is summarized and continues. Use
`syzygy configure CHAT --compaction off` to stop that, or `on` for a chat
created before this was the default.

### Change a chat's settings

The button below the input shows the chat's agent, model and reasoning level.
Click it to change the agent, model, reasoning, Fast mode or permissions.
**More** adds the context window, harness, summaries and tools. The panel
offers only what the model supports. A dot marks a setting that differs from
the agent's own, and the arrow beside it returns to that.

A change is saved at once, noted in the conversation, and sent with your next
message. Until then nothing goes to the provider. Syzygy asks first when that
message would make the provider process the conversation again, and says about
how many tokens: when the conversation goes to another provider or account,
or when the change can't be added to the end of what was already sent. It
also asks before a context window too small for the chat, which is then
summarized. The settings can't be changed while a turn runs.

**Edit agent** opens the saved agents, each with three tabs. **General** has the
name, model, reasoning, Fast mode, context window, harness and summaries.
**Instructions** adds to the harness's prompt or replaces it. **Access** has
the permissions, tools, skills, and the agents it can hand tasks to. Saving
changes the agent for new chats. **Save and use in this chat** also gives the
open chat the agent's saved settings.

### Follow a turn

While a turn runs, its prompt, assistant text, and tool activity stay visible.
On completion the turn folds to its final reply. Use the copy icon beside
**Show work** to copy the entire reply as Markdown. **Show work** reopens the
prompt, tool arguments, and results in order. Each tick on a pane's left edge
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
`syzygy models`. Add `--provider claude`, `deepseek` or `openrouter` to list
another provider's models. The terminal prints a chat ID. Use `syzygy list`, `syzygy show ID`,
and `syzygy resume ID` to return to it. Enter `/quit` to leave an interactive
chat. Workspace reads are available automatically. Edits show an exact
replacement preview. Edits and commands require approval in an interactive
terminal. Approved commands run with the current OS user's permissions.

To use Claude with an API key, set `ANTHROPIC_API_KEY` to a key from the
[Claude Console](https://platform.claude.com) and start a chat.

```text
syzygy chat --provider claude --model claude-opus-5-5 --workspace .
```

To use a Claude Code subscription, sign in with `syzygy login --provider
claude-subscription` (or use an existing `claude auth login`), or set
`CLAUDE_CODE_OAUTH_TOKEN` to a token from `claude setup-token`. Syzygy reads the
Claude Code credential file under `CLAUDE_CONFIG_DIR` or `~/.claude` and calls
the Messages API with that subscription:

```text
syzygy chat --provider claude-subscription --model claude-opus-5-5 --workspace .
```

Syzygy calls the Messages API directly. DeepSeek reads `DEEPSEEK_API_KEY` and
OpenRouter reads `OPENROUTER_API_KEY`. The key or subscription belongs to the
chat: resume it with the same key or account. The
[adapter documentation](src/runtime/adapters/anthropic-messages/README.md)
describes the requests and the comparison with Claude Code's.

The default data directory is `~/.syzygy`. Set `SYZYGY_HOME` to use another
private directory. It contains the optional agent catalog, a `skills` folder and
a separately locked ChatGPT account grant; chats live in the database. Windows protects the grant with current-user DPAPI. Unix uses
an owner-only directory and file. `syzygy logout` forgets the ChatGPT grant,
and `syzygy logout --provider claude-subscription` removes the Claude Code sign-in.

## Configure agents

Edit agents in the desktop app, or write them in `SYZYGY_HOME/agents.json` or a
file passed with `--config PATH`. In this example the primary agent uses a
ChatGPT subscription and can hand tasks to the research agent, which uses
OpenRouter. The coding agent uses Claude.

```json
{
  "agents": {
    "primary": {
      "provider": "chatgpt", "model": "gpt-6.1-sol", "reasoning_effort": "medium",
      "delegates": ["research"]
    },
    "coding": {
      "provider": "claude", "model": "claude-opus-5-5", "reasoning_effort": "high",
      "fast": true, "instructions": "Run the tests before you finish."
    },
    "research": {
      "provider": "openrouter", "model": "deepseek/deepseek-v4.1-flash",
      "permissions": "read-only", "tools": ["read-files", "search"]
    }
  }
}
```

| Setting | Value |
| --- | --- |
| `provider`, `model` | Required. A provider's models are in `syzygy models --provider NAME` |
| `reasoning_effort` | A level the model has. Its default when left out |
| `fast` | `true` or `false`, for a model with a faster service. Its default when left out |
| `context_window` | Tokens the conversation may fill, up to the model's limit |
| `harness` | `claude-code`, `codex`, `dsh` or `plain`. The model's own when left out |
| `compaction` | `on` summarizes a chat that no longer fits, `80%` does so at that share of the window, `off` never does |
| `instructions` | Added to the harness's prompt, or used alone with `"replace_prompt": true` |
| `permissions` | `read-only`, `ask`, `accept-edits` or `autonomous` |
| `tools` | What the agent may use. A coding agent's tools when left out |
| `skills` | Names of Markdown files in `SYZYGY_HOME/skills`, without `.md` |
| `delegates` | Saved agents it can hand tasks to |
| `delegation_budget` | How many tasks it can hand out in one chat, 16 when left out |

`tools` takes `shell`, `read-files`, `write-files`, `search`, `view-images`, `ask-operator`, and the provider's own
`web-search`, `web-fetch` and `code-execution` for a model that has them.

One agent must be named `primary`: it is the default for chats without
`--agent`. Start another with `syzygy chat --agent research --workspace .`. A
delegate never has more permission than the chat that hands it a task. A new
chat records the agent as it is then, so later edits don't change it.

Change a saved chat with `syzygy configure`. The change goes out with the
chat's next message, and `--reset` returns a setting to the agent's own.

```text
syzygy configure CHAT --reasoning high --fast on
syzygy configure CHAT --provider claude --model claude-opus-5-5
syzygy configure CHAT --agent coding
syzygy configure CHAT --reset reasoning
```

A resumed chat checks its original subscription account or API key before
executing pending work. After rotating a key, start a new chat.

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
operator authority. `Engine::reprocessing` tells why a change would make the
next request process the conversation again. The CLI accepts `--harness` and `--permissions`.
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
