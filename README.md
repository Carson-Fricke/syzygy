# Syzygy

Syzygy is a Rust coding harness and an embeddable agent runtime. The terminal
app keeps chats in SQLite and supports ChatGPT and Claude Code subscriptions
as well as OpenRouter profiles. FCA embeds the same runtime and supplies its
application persistence.

## Open the desktop app

The GPUI desktop app opens the saved chats for a workspace and uses the same
SQLite history, agent profiles, and provider sign-ins as the terminal.

```text
cargo run --locked -p syzygy --features desktop -- ui --workspace .
```

Use `--agent NAME` to select a configured agent, or pass an ad hoc model such
as `--provider claude-code --model sonnet`. To open a specific conversation,
pass `--chat ID`. To install the desktop command, run
`cargo install --locked --path src/app --features desktop`.

While a turn runs, its prompt, assistant text, and tool activity stay visible.
On completion the turn folds to its final reply. **Show work** reopens the
prompt, tool arguments, and results in order. Each tick beside the left sidebar
represents one turn. Hover to preview its prompt and reply, then click to jump.
You can also tab to the ticks, browse with the arrow keys, and press Enter to jump.
Enter adds a line in the composer and Ctrl+Enter sends
(Cmd+Enter on macOS). Workspace edits and commands show an approval preview
in the conversation. Reasoning streams beside the answer while the model works.

**Stop** ends a running turn and keeps the text streamed so far. Sending a
message while a turn runs stops it at the next step and starts the new turn.
A temporary provider failure is retried automatically, and the composer shows
the wait.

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

To use a Claude subscription, install Claude Code on your `PATH`, sign in with
your Claude account, and start a chat.

```text
claude auth login
syzygy chat --provider claude-code --model sonnet --workspace .
```

Claude Code manages the login and sends the model requests. Check the active
account with `claude auth status`. The [adapter documentation](src/runtime/adapters/claude-code/README.md)
includes the reproducible HTTP wire comparison.

The default data directory is `~/.syzygy`. Set `SYZYGY_HOME` to use another
private directory. It contains the SQLite chat log and a separately locked
ChatGPT account grant. Windows protects the grant with current-user DPAPI. Unix uses
an owner-only directory and file. `syzygy logout` forgets the ChatGPT grant.
Use `claude auth logout` to sign out of Claude Code.

## Configure agents

Save agent descriptions in `SYZYGY_HOME/agents.json` or pass
`--config PATH`. In this example the primary agent uses a ChatGPT subscription
and the research agent uses OpenRouter. The coding agent uses Claude Code.

```json
{
  "profiles": {
    "plan": {"provider": "chatgpt", "model": "gpt-5.4", "reasoning_effort": "medium"},
    "claude": {"provider": "claude-code", "model": "sonnet"},
    "router": {"provider": "openrouter", "model": "deepseek/deepseek-v4.1-flash"}
  },
  "agents": {
    "primary": {"model_profile": "plan"},
    "coding": {"model_profile": "claude"},
    "research": {"model_profile": "router"}
  }
}
```

Use model slugs available to your account. Start the selected agent with
`syzygy chat --agent research --workspace .`. Without `--agent`, the chat runs
the primary agent, and an agent the catalog does not list uses the primary
agent's profile. OpenRouter profiles read
`OPENROUTER_API_KEY` from the environment. A new chat records its provider,
model, and workspace. A resumed chat checks its original subscription account or
OpenRouter key before executing pending work. After rotating an OpenRouter key,
start a new chat.

When an interrupted tool call has no recorded outcome, inspect the workspace
or job system and record the verified result with
`syzygy resolve ID CALL_ID --result "verified outcome"`, then resume.

## Embed the runtime

The terminal app lives in `src/app/`. The coding agent it runs, with its
workspace tools, lives in [`src/agent/`](src/agent/). The
[runtime](src/runtime/core/) exposes the shared execution APIs and defines no
agents or tools of its own. Its core groups the model contracts, agent
configuration, turn engine, and workflow policies. Concrete model providers and
SQLite live in [`src/runtime/adapters/`](src/runtime/adapters/).

The workflow callback contract supports Rust callables and local executable
commands. See the [runtime documentation](src/runtime/core/README.md) for the JSON
protocol, invocation retention, and timeout behavior.

Use `runtime::config::AgentCatalog` to resolve agent model profiles. The host
names the default agent whose profile serves any agent the catalog does not map.
`runtime::contracts::model` defines the provider contract every adapter
implements: a credential-free `connection`, its `capabilities`, and a `stream`
of reasoning and text deltas that ends in one checked reply. Failures carry a
kind that says whether to retry, sign in again, or give up. Dropping a stream
cancels the request. `runtime::conversation` drives ordered events, turn
execution, and tool claims. Hosts implement its storage port and a `TurnHost`
that executes tools, receives output, and can stop a turn.
Features `responses`, `claude-code`, and `openrouter` expose their provider crates
through `runtime::responses`, `runtime::claude_code`, and `runtime::openrouter`.
The `sqlite` feature exposes the local conversation store in `runtime::sqlite`.

Run the workspace checks from this repository root.

```text
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
```

Initial source copied from FCA commit `36212e98`.
