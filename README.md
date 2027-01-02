# Syzygy

Syzygy is a Rust coding harness and an embeddable agent runtime. The terminal
app keeps chats in plain local files and supports ChatGPT and Claude Code
subscriptions as well as Anthropic, DeepSeek and OpenRouter API keys. FCA embeds
the same runtime and supplies its application persistence.

## Open the desktop app

The GPUI desktop app groups saved chats by workspace and uses the same
history, agents, and provider sign-ins as the terminal. The workspace
you open appears first.

```text
cargo run --locked -p syzygy --features desktop -- ui --workspace .
```

On Windows, run `./scripts/install-desktop.ps1` to install an optimized build in
your user Programs folder. The installer looks for the Windows SDK shader
compiler (`fxc.exe`) automatically. You can set
`GPUI_FXC_PATH` to its full path. You can pin the Start menu entry
to the taskbar. The installed app opens this checkout without a terminal.
When building in a temporary worktree, pass `-Workspace C:\path\to\syzygy`
to the installer to choose the permanent checkout. The installer records
that path in `Syzygy.workspace` beside the executable.
Close the installed app and rerun the installer to update it after a code change
or moving the checkout.

For a first chat without an agent catalog, sign in with `syzygy login`.
Both `ui` and `chat` then use the first model listed by `syzygy models`.
To use the Codex backend, run `syzygy login codex` and select Codex in the
model picker or pass `--provider codex --model MODEL_SLUG`.
Use `--agent NAME` to select a configured agent, or pass an ad hoc model such
as `--provider claude --model claude-opus-5-5` or
`--provider claude-subscription --model claude-opus-5-5`. To open a specific conversation,
pass `--chat ID`. To install the desktop command, run
`cargo install --locked --path src/app --features desktop`.

Click **+** in the composer to choose images or paste an image with
**Ctrl+V** (**Cmd+V** on macOS). Each image gets a thumbnail above the
composer and a marker like `[Image 1]` at the cursor. Click **×** on a
thumbnail or delete its marker to remove the image. When you send, Syzygy
numbers the remaining attachments in order and replaces their markers with
references like `[Attached image 1]`. Choose a model that accepts images.
You can attach up to 10 PNG, JPEG, GIF, WebP or BMP images per message,
up to 20 MiB each. Provider limits may be lower.

Click **Open workspace** to choose another folder. Hover over a workspace
and click the compose icon to start a new chat there.
The **â€¦** menu opens the folder or copies its path. Click the folder name
or its chevron to collapse or expand its chats. Use the title bar's **Back** and **Forward** arrows to
revisit chats, drafts, and subagents across workspaces.

Use **… → Rename** beside a saved chat's title, even while the chat is running.
Its original prompt stays in the transcript. A green chat icon indicates a
running chat.

A blue dot marks a chat whose run ended while you were away from the end of
its transcript or from the Syzygy window. Opening the chat at its end, or
scrolling there, clears the dot. **… → Mark as unread** sets it by hand and
**Mark as read** clears it. A chat you mark while reading it stays marked
until you leave and come back. While a transcript is scrolled up, the arrow
to the left of the composer returns to its end.

Drag a chat onto another chat of the same workspace to move it there. It
lands above a chat higher up and below one further down. New chats still
arrive on top. Forks stay under their source.

Drag the sidebar's right edge to resize it. Pull it toward the left edge of
the window to collapse it, then drag the slim grip to the right to reopen it.

### Application settings

Click the **Settings** gear on the left of the window header or press **Ctrl+,**
(**Cmd+,** on macOS). The header stays in place while Settings replaces the
workspace. **Back** or **Esc** returns to the previous page. Click the gear
again to return to your tabs with unsent text intact.
Use **List** or **Grid** in each category. Select an item to inspect it,
then use **Edit** for a full-page editor. Narrow windows show the list and
details one at a time.

- **User settings** sets default permissions and harness for new chats.
  Explicit launch options and saved agent choices take precedence. On
  Windows, **Play a sound when a chat finishes** plays the system
  notification sound whenever a run ends without being stopped. It is off
  by default.
- **Providers** opens account usage, local activity and available models
  together. The provider supplies account limits or balances when available.
  Syzygy groups recorded requests across workspaces by account and model.
  Use **Manage connection** to change sign-in or a session key. API keys
  entered here last until removed or the app exits. Environment variables
  remain the persistent option.
- **Agents** uses the current catalog, including an explicit `--config`.
  Use **Access** to assign tools and skills. **Tools** and **Skills** let
  you turn off defaults for new chats without changing saved assignments.
  These defaults do not enforce a security policy on existing chats.
- **Skills** renders Markdown for reading. **Edit** opens the source of
  personal files and `skills/<name>/SKILL.md` bundles. **Plugins** manages
  local packages of Markdown skills in `plugins.json`. A skill from a
  package is named `package/skill`.
- **Tools** describes each agent grant. **Run commands** links to
  **MCP servers**, where you edit `mcp.json`. An empty `allowed_tools`
  list permits resources only. MCP still uses the Run commands grant.
- **Hooks** runs local commands from `hooks.json`. **User input** and
  **Model output** scripts can pass, replace or block message text in
  desktop and terminal chats. The editor shows the [JSON contract](docs/integrations.md#message-hooks).
  Enable only trusted scripts. An enabled output hook holds the reply
  until it passes, so text appears all at once. **After run** commands
  still require approval for each successful desktop run.
- **Workflows** edits saved definitions in `workflows.json`. Built-in
  workflows are available for inspection.

Settings uses `SYZYGY_HOME` (normally `~/.syzygy`). Personal defaults,
favorite models and category view choices live in `settings.json`. Saving a server, plugin or
hook leaves it disabled until you explicitly enable it. The circular arrow
beside the section title reloads changes from disk. See the [integration design](docs/integrations.md)
for planned extensions.

### Work in multiple panes

Click a chat to open it or focus its existing tab. Shift-click to open
another view alongside it. Each tab has its own composer, unsent text,
scroll position and expanded turns. Both views of a chat follow the same
conversation. Sending from either view goes to that chat.

Drag a tab onto another tab to reorder it, into a pane to join its group,
or to an edge to split the pane. Drag a divider to resize. Choose one, two
or three panes at the right end of the top tab row. In narrow panes, open
**Pane layout** there. Switching layouts keeps your tabs open.

| Shortcut on Windows and Linux | Action |
| --- | --- |
| Ctrl+K | Find a chat, run or agent |
| Ctrl+N | Start a chat in the focused workspace |
| Ctrl+\ or Ctrl+Shift+\ | Split right or down |
| Ctrl+1, Ctrl+2, Ctrl+3 | Focus the first, second or third pane |
| Ctrl+Tab or Ctrl+Shift+Tab | Cycle tabs within a pane |
| Ctrl+W | Close a view without stopping its work |

Closing a tab with an unsent draft asks for a second close to discard it.
On restart, Syzygy restores the layout, tabs, unread marks and sidebar order
for saved chats from `desktop-layout.json` in the accounts directory. Unsent
text stays in memory.

### Browser and web tools

On Windows x64, click the globe or press **Ctrl+T** to open a browser pane
beside a chat. Use **Ctrl+L** to focus the address, **Ctrl+R** in the page
to reload and **Ctrl+W** to close. Drag browser tabs and dividers just like
chat tabs. Each browser tab has its own in-memory session. Browser pages
are omitted from the saved layout. For local development, enter an address
such as `localhost:3000`.

The sandboxed CEF host in `src/app/browser/` is a Rust package of its own,
outside the workspace. The desktop installer builds it with Cargo. The `cef`
crate compiles CEF's wrapper library, which needs the Visual Studio C++ tools
with CMake and Ninja. The build uses the pinned, SHA-256 verified Windows x64
Minimal package in `scripts/browser.ps1`, so the crate never downloads CEF
itself. The app provisions the engine on first use, reusing the installer
download when available. A source build runs that script with `-Build` when
the first pane opens.
Run `./scripts/test-browser.ps1` for a local two-pane smoke test.
Set `SYZYGY_CEF_SOFTWARE=1` to use CPU painting if GPU texture sharing fails.

New Codex chats include web search and URL fetching by default. Claude
Code exposes WebSearch and WebFetch with its shell tools. Both harnesses
share the search backend. Claude Code uses hosted fetch when supported
and the app's public URL reader otherwise.

Existing chats keep their saved grants. To change them, open chat settings,
expand **More** and choose **Tools**, or edit the saved agent. An explicit
agent tool list replaces the defaults. Web actions follow command approvals.

| Tool | Access |
| --- | --- |
| **Search web (auto)** · `search_web` | Uses `EXA_API_KEY`, then `TAVILY_API_KEY`, otherwise the model's hosted search when supported. Set `SYZYGY_WEB_SEARCH` to `exa`, `tavily` or `hosted` to pin one backend. |
| **Fetch URL as Markdown** · `fetch_url` | Reads public HTTP(S) pages without browser cookies or JavaScript. Checks every redirect. Each response is limited to 2 MiB and pages through 16,000 characters at a time. |
| **Control browser** · `browser` | Lists and controls tabs in the calling chat on Windows Desktop, including local sites. Can read rendered text, click, fill, scroll, inspect recent console and network events and save viewport PNGs to the temporary folder. |

Use **Ask** permissions to review actions before they run. A tab you sign
into can expose its visible contents to an agent with browser access.
Grant access only to chats you trust. Manual browsing works with all
three tools disabled.

### Preview HTML from chat

Click **Preview HTML** on an HTML code block to run it above the composer.
**Open beside chat** moves the same page to a browser tab and keeps its state.
Click an HTML file link to open it beside the conversation. **View source**
shows the HTML as read-only text. **Show preview** loads the interactive page
again. Switching views reloads the page.

Workspace links can be relative paths, absolute Windows paths or local
`file:` URLs. Other workspace files open in Explorer with the file selected.
Web links open in a Syzygy browser tab. Ctrl-click a web link to use your
default browser.

File previews serve static assets from the HTML file's folder and its
subfolders. Editing the page or a loaded stylesheet, script or image reloads
the preview. Snippets run from memory without access to workspace files.
Previews use a temporary loopback address and restrict scripts and resources
to the preview origin. Use a local development server for applications that
need an API, external dependencies or a build step.

### Workflows

Ask the primary agent to run any registered workflow. It gets
`launch_workflow` by default. For a dedicated coding intake agent, choose
**software-factory** or use `syzygy chat --agent software-factory`.

Tests run alongside two independent architecture reviews. With the default
ChatGPT primary, Claude Opus 5.6 reviews through Claude Subscription. Both
reviewers must approve the tested revision using the active architecture
review skill. The bundled skill asks each reviewer for at least 9/10 on
ontology adherence and an overall mean of at least 9/10. See the
[software factory guide](docs/workflows.md#software-factory) for the
migration decision and delivery rules.

Workflow runs appear inside the launching chat and in the sidebar. Choose
**Open run** to inspect the graph in its own pane. Drag to pan and use the
wheel to zoom at the pointer. **Fit** centers the whole graph. Select a
phase, route, or feed to inspect its details below the graph. The details
scroll independently. **Agents** expands the phase groups and **Messages**
shows deliveries. Use **History** to inspect a previous event and **Return
to live** to resume following the run. The inline graph stays live.

**Phase history** can follow the latest attempt or pin an earlier one.
Run and phase panes have no composer. Open a conversation to send a message
or answer an agent's question.

On startup the desktop resumes unfinished workflows in their original chats,
even if their tabs are closed. A run waiting for approval still waits for your
answer. **Stop** prevents automatic resumption. Queued, cancelled, failed and
completed runs stay as they are.

See [registering and inspecting workflows](docs/workflows.md) for the
workflow catalog, subscriptions, and replay API.

### Navigate a chat tree

A chat's chevron reveals its runs, subagents and forks. Select an interactive
delegate to steer it while it works. Hover over a completed turn and choose
the fork icon below the reply to continue independently in the same workspace.
Running delegates still report only to the original.

Hover over an idle saved chat in the sidebar and open **…** to **Archive** or
**Delete** it. To bring a branch back, choose **Show archived** and then
**Restore** from its menu. Confirming deletion removes the chat and all
its linked descendants.

See [branching and checkpoint lifetimes](docs/branching.md) and
[paired harness evaluations](docs/evals/README.md).

The ring to the right of the agent selector shows how much of the context
window the next request would fill, including the current draft. A dashed ring
means the model's context window is unknown. The meter uses the last reported input count when available
and estimates the breakdown locally from the system prompt, tool schemas,
messages, calls and results. Other input accounts for any excess the provider
reported. The window is the one chosen for the chat, or the model's own.

Click the ring to open **Providers**. Choose the primary account or one
used by an active agent. **Account usage** shows the limits, reset times or
balances available from that connection. Refresh checks the provider without
sending a prompt. **This chat** counts completed requests for that account
across the chat and its agents, excluding inherited history and separate forks.
Cached input and reasoning are included in input and output respectively.
A dash means no count was reported. An asterisk marks a partial subtotal.
Switch to **Context** for the estimated input breakdown and window settings.

A chat that no longer fits its model is summarized and continues. Use
`syzygy configure CHAT --compaction off` to stop that, or `on` for a chat
created before this was the default.

### Change a chat's settings

The button below the input shows the chat's agent, model and reasoning level.
Click it to change the agent, model, reasoning, Fast mode or permissions.
**More** adds the context window, harness, summaries and tools. The panel
offers only what the model supports. A dot marks a setting that differs from
the agent's own, and the arrow beside it returns to that.

Hover over a model in the list and click its star to add it to **Favorites**
at the top. Click the star again to remove it. The agent editor's model list
shows the same favorites.

Choose **Apply** to save the changes. On a new draft, clicking outside
after choosing only an agent also keeps that choice. Use **Cancel** to
discard it. If a reply is streaming, **Apply and
continue** interrupts it and retries the same input with the new settings.
Completed work stays in the chat. A running tool finishes, and any remaining
calls from the old reply are skipped. An idle chat stays idle.

New Syzygy chats default to **Autonomous** unless the agent or operator
sets another mode. Enabled tools can edit files and run commands without
an approval prompt. Use **Ask** for per-action review. Existing chats keep
their saved mode. Changing permissions also updates pending approvals for
that chat. A delegate keeps its own restrictions.

Applying only permissions leaves the current reply running. A running tool
finishes, and the next tool uses the new policy. Claude Code adds its bypass
guidance once, on the first request in Autonomous mode. Codex sends policy
changes before the next user prompt, including a filesystem update when
switching into or out of Read Only. Accept Edits keeps the Ask command policy
for Codex. Claude has no separate Read Only message.
Fast mode selects the service tier for the next request. Reasoning changes
use a request option or an incremental update, depending on the provider.
All three keep earlier messages intact. A normal request may still
include the conversation history. The provider controls cache reuse.

Syzygy asks before sending the chat to a different provider or account,
changing settings that require reprocessing, or shrinking the window enough
to require a summary.

**Edit agent** opens the saved agents, each with three tabs. **General** has the
name, model, reasoning, Fast mode, context window, harness and summaries.
**Instructions** adds to the harness's prompt or replaces it. **Access** has
the permissions, tools, skills, and the agents it can hand tasks to. Saving
changes the agent for new chats. **Save and use in this chat** also gives the
open chat the agent's saved settings.

### Follow a turn

Your prompt stays visible above the answer. While Syzygy works, updates and
questions appear inline. Fenced code blocks render as text arrives. Click the
chevron under the prompt to see the work and any reasoning the provider shares.
Expand a tool call to inspect its arguments and result. When the turn ends,
the work folds away and the final answer stays visible. A direct answer with
no intermediate work has no chevron. Hover over a turn to reveal the copy
icon below the reply and copy it as Markdown.

When a turn launches subagents, consecutive launches appear together under
**Agents**. Their names, assignments and current statuses stay visible alongside
the turn's updates after the answer arrives. Tool calls before and after each
block have separate counts and expand independently. Click an agent to open
its conversation and use **Back** to return. Shift-click to open it beside the
parent. A failed agent gives its reason below its row. Each pane keeps its
own expanded details and scroll position.

Notices about the work, such as an automatic continuation, fold into it as
short rows that open to show the reason. A failure that needs your next
message appears once, at the end of the turn it stopped.

A message from another agent appears as a single line on the right, with the
agent's name and the start of its text. Click it to read the whole message, and
choose **Open chat** to go to the agent that sent it. In an agent's own chat,
follow-ups from the chat it works for look the same under **Primary**.

Long prompts fade out after eight lines. Click the chevron inside the message
to expand it or fold it back up.

Each tick on a pane's left edge represents one turn. Hover to preview its prompt
and reply, then click to jump. You can also tab to the ticks, browse with the
arrow keys, and press Enter to jump. When you scroll up, a down arrow appears
below the ticks. Click it to return to the latest reply.

In an idle chat, Enter sends the message. Ctrl+Enter (Cmd+Enter on macOS)
works like Enter. Shift+Enter adds a line. Workspace edits and commands
show an approval preview in the conversation.

The input starts at one line and grows up to six lines. During a reply,
an empty composer shows a stop square. Press it to end the turn and keep
the text streamed so far. With a draft in a busy chat, press Enter or click
the send arrow to open the menu above it. Use Up, Down or Tab to switch
choices. Press Enter again to confirm, click an option, or press Escape to
keep editing.

- **Steer** is selected first. The current reply ends at its next boundary
  and work continues with the new message, marked **Interrupted**. Tools that
  are already running finish first.
- **Queue** holds the message until the current run finishes. Queued messages
  appear above the composer and run in order, one per turn. Click the × to
  take one back. Stopping a run or encountering an error returns pending
  messages to drafts or unsent messages. The queue lasts for this desktop
  session.

A temporary provider failure, including an OpenAI overload reported midstream, is retried
automatically in the same turn, first within seconds and then after longer
waits, and the composer shows the wait. A curved arrow resumes interrupted
work. In the desktop and CLI, chats, agents and workflows continue automatically
when the runtime yields with work ready. This adds no message to the model's
history.

Independent shell reads in one reply can run together. Codex scripts can
submit reads together with `Promise.all`. Separate `await` statements keep
their order. Syzygy recognizes simple inspection commands such as `git diff`,
`rg`, `ls` and `Get-Content`. Commands it cannot classify, edits, interactive
sessions and working directory changes stay ordered. Each call keeps its own
approval checks and the model receives results in request order.

Codex code-mode values saved with `store` persist in the conversation log.
On desktop, interactive commands run in separate session processes so
`write_stdin` can reconnect after the app closes. Stop ends the session.
A machine restart ends live processes. If a session is lost, check its
recorded outcome and the workspace before repeating a command.

## Run the coding app

```text
cargo install --locked --path src/app
syzygy login chatgpt
syzygy models
syzygy chat --model MODEL_SLUG --workspace .
```

ChatGPT and Codex are independent providers. Both use Syzygy's agent loop
and support the Codex harness. Choose the connection with `--provider` in
`chat` or `ui`, in the desktop model picker, or with `provider` in an agent
definition.

| Provider | Responses endpoint | Sign-in |
| --- | --- | --- |
| `chatgpt` (default) | `https://api.openai.com/v1/responses` | `syzygy login chatgpt` prints a browser sign-in link |
| `codex` | `https://chatgpt.com/backend-api/codex/responses` | `syzygy login codex` links a signed-in Codex CLI |

For the Codex connection, sign in with `codex login` first if needed. Then
choose a model from the Codex list.

```text
syzygy login codex
syzygy models --provider codex
syzygy chat --provider codex --model MODEL_SLUG --workspace .
```

The link uses the CLI workspace selected by `CODEX_HOME`. Syzygy uses the
local Codex App Server only for account access. Each provider has its own
model list and credentials. Neither retries on the other endpoint.
`syzygy logout codex` removes only the link and leaves the CLI signed in.
`syzygy logout chatgpt` forgets only the browser grant. Existing chats
keep their provider and account binding. See the
[adapter documentation](src/runtime/adapters/openai-responses/README.md).

Pick a slug from `syzygy models`. Add `--provider claude`, `deepseek` or `openrouter` to list
another provider's models. The terminal prints a chat ID. Use `syzygy list`, `syzygy show ID`,
and `syzygy resume ID` to return to it. Enter `/quit` to leave an interactive
chat. Workspace reads are available automatically. Use `--permissions ask`
to review edits and commands in an interactive terminal. Commands run with
the current OS user's permissions.

To use Claude with an API key, set `ANTHROPIC_API_KEY` to a key from the
[Claude Console](https://platform.claude.com) and start a chat.

```text
syzygy chat --provider claude --model claude-opus-5-5 --workspace .
```

To use a Claude Code subscription, sign in with `claude auth login` first if
needed, then run `syzygy login --provider claude-subscription` to copy that
sign-in into Syzygy's own grant (or set `CLAUDE_CODE_OAUTH_TOKEN` to a token from
`claude setup-token` before running that login). Syzygy calls the Messages API
with that subscription and never writes Claude Code's files:

```text
syzygy chat --provider claude-subscription --model claude-opus-5-5 --workspace .
```

Syzygy calls the Messages API directly. DeepSeek reads `DEEPSEEK_API_KEY` and
OpenRouter reads `OPENROUTER_API_KEY`. The key or subscription belongs to the
chat: resume it with the same key or account. The
[adapter documentation](src/runtime/adapters/anthropic-messages/README.md)
describes the requests and the comparison with Claude Code's.

To use GitHub Copilot, run `syzygy login --provider github-copilot`, open the
printed link and enter the device code, then choose a Copilot model. Syzygy
keeps its own `copilot.grant` and calls each model through the endpoint its
account list selects (Messages, Responses or Chat Completions):

```text
syzygy login --provider github-copilot
syzygy models --provider github-copilot
syzygy chat --provider github-copilot --model MODEL_SLUG --workspace .
```

The default data directory is `~/.syzygy`. Set `SYZYGY_HOME` to use another
private directory. It contains the optional agent catalog, a `skills` folder,
the ChatGPT, Claude and GitHub Copilot grants, and the Codex link. The ChatGPT
grant and Codex link have separate locks. Windows protects the grants and link
with current-user DPAPI. Unix uses an owner-only directory. `syzygy logout`
defaults to ChatGPT. `syzygy logout --provider claude-subscription` removes only
Syzygy's grant and leaves Claude Code signed in; `syzygy logout --provider
github-copilot` removes only the Copilot grant.

Chats live there too. `chats/` has one readable JSON Lines file per
conversation, including each sub-agent's, and `attachments/` has the files they
refer to and a copy of each request sent to a model. The text is not encrypted.
To back up, copy both folders. The desktop app and terminals can use them at the
same time. Keep the directory on a local disk, and close Syzygy before editing a
chat's file. The [storage format](src/runtime/adapters/files/README.md) covers
recovery and limits.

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
| `permissions` | `read-only`, `ask`, `accept-edits` or `autonomous` (default) |
| `tools` | What the agent may use. A coding agent's tools when left out |
| `skills` | Names of Markdown files in `SYZYGY_HOME/skills`, without `.md` |
| `delegates` | Saved agents it can hand tasks to |
| `delegation_budget` | How many tasks it can hand out in one chat, 16 when left out |

`tools` takes `shell`, `read-files`, `write-files`, `search`, `view-images`, `ask-operator`, `plan-mode`,
`search_web`, `fetch_url`, `browser`, `launch_workflow`, and the provider's own
`web-fetch` and `code-execution` for a model that has them. The older
`web-search` name selects `search_web`. Codex and Claude Code share the
[web search and MCP configuration](src/definitions/harness/README.md#web-search-and-mcp).

The primary Codex agent can delegate even with an explicit tool list.
Set `"delegation_budget": 0` to turn off built-in delegation. Custom
delegates take precedence over the built-in worker.

One agent must be named `primary`: it is the default for chats without
`--agent`. Start another with `syzygy chat --agent research --workspace .`. A
delegate never has more permission than the chat that hands it a task. A new
chat records the agent as it is then, so later edits don't change it.

If you added a delegate after starting a chat, open **Chat settings → Agent**
and select the updated agent again. This reloads all its saved settings.
Reapply any chat-specific overrides before confirming. For example,
`syzygy configure CHAT --agent primary --reasoning xhigh` reloads the primary
agent and sets extra-high reasoning. A model override on `spawn_agent` stays
with the delegate's provider and account. For a task on another provider,
ask the chat to use the saved delegate by name.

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

The terminal and desktop share the same [application defaults](src/app/definitions/).
They compose the reusable coding agent with the operator's catalog and tool grants.
The model family selects Claude Code, Codex, DSH or Plain unless the agent chooses
a profile explicitly.

See [the architecture ontology](ONTOLOGY.md) for canonical owners and
permitted dependencies. Codex and Claude Code load the checkout's root
`ONTOLOGY.md` with project instructions, including in a nested workspace.
The map is optional in other projects. Keep it within 32 KiB. An unreadable
or oversized map produces a diagnostic and prevents a new factory launch.
Run `python scripts/check-architecture.py` to check direct production dependencies
between workspace crates. CI uses the most specific scope for each Cargo manifest
to select its `Uses` rules. File coverage and behavioral ownership are reviewed
separately by the architecture reviewers.

The runtime supplies the graph types and driver through `runtime::workflows`
and `runtime::engine`. Register concrete workflows from the consuming application.
Place shared workflows in `src/definitions/workflows/` and app defaults in
`src/app/definitions/workflows/` when adding them. The same ownership rule
applies to skills, tools and agents. Runtime crates never depend on definitions.
Reusable definitions never depend on the app.

Select only the crates the host needs. `syzygy-coding-agent` provides a configurable
specification without a profile dependency. `syzygy-plain` accepts a host's own tools.
`syzygy-harness` registers the coding profiles and uses `syzygy-local-tools` for
workspace operations. Enable the runtime's `workspace` feature to use its file and
skill readers independently.

See [ownership and dependencies](ONTOLOGY.md) when extending the system.
Register limits and defaults with `Registries::register_model` for each provider,
account and model. The harness supplies the tool contract and presentation
preferences. Preserve the canonical schema for local validation. Each provider
adapter composes shared projection, replay and transport utilities to render
the request its protocol accepts. Adding another adapter should require no
special cases in a tool, harness or workflow.

See the [runtime documentation](src/runtime/core/README.md) for execution and recovery.

Create an immutable definition with `runtime::engine::configuration::AgentSpec`.
Call `default_config()`, select parameters and pass the result and workspace
facts to `Engine::create_configured`. Use `configuration_at` to inspect
a historical resolution. Changes require the expected log position and
operator authority. `Engine::reprocessing` tells why a change would make the
next request process the conversation again. The CLI accepts `--harness` and `--permissions`.
`Host::resources` supplies the actor, grants, registries, policy and facts.
The compiler resolves a `ProviderSpec` model row, including its `Support`
and wire format. The engine selects a transport by the full `ProviderBinding`.
Each provider model advertises its wire contract and revision. Settings → Providers
shows the installed convention. Settings → Agents → Wire contract defaults to
Automatic. Pinning the displayed revision requires that exact convention before
the request can run. The harness can be selected separately. Existing chats
without a contract record use their original provider’s v1 convention.

To delegate across providers, add the saved agent to the primary agent’s
delegates. In the Codex harness, `list_agent_models` lists each available
role, provider, model and default. Use the role as the `task_name` in
`spawn_agent`, or select a model unique to one role. If several roles
match, specify the role. The returned task path works with `send_message`
and `followup_task`.

Saved roles start with a fresh conversation by default. In Code Mode,
Codex calls `tools.spawn_agent`, `tools.send_message` and
`tools.followup_task` through `functions.exec` so the message originates
as plaintext. Send only the context intended for the destination. Full
history and provider-encrypted assignments require the original provider,
account, model and contract. Built-in workers retain their native defaults.

The standalone wire crates under `src/runtime/codecs/` implement Responses,
Messages and Chat Completions. Adapters depend on their chosen format and
supply model defaults, account scope and delivery. Another provider can reuse
a format without importing an existing provider or its credentials.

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
Features `responses`, `anthropic`, `copilot`, and `openrouter` expose their provider crates
through `runtime::responses`, `runtime::anthropic`, `runtime::copilot`, and `runtime::openrouter`.
The `postgres` feature exposes `runtime::postgres::PostgresLog`, the log in
PostgreSQL. The `files` feature exposes `runtime::files::FileLog`, the log in
[plain local files](src/runtime/adapters/files/README.md). A host can supply its
own `Log`. The trait's module lists what it must guarantee, and
`runtime::storage::conformance` checks it.
`runtime::storage::MemoryLog` keeps a log in memory for tests and short-lived
hosts.

Run the workspace checks from this repository root. The PostgreSQL adapter,
which other hosts use, needs a test database. With Docker running, start one
from PowerShell:

```text
./scripts/postgres.ps1
```

It runs PostgreSQL 17 on loopback port 5434 and saves its URL as
`SYZYGY_TEST_DATABASE_URL` in the git-ignored `.env` file, where the tests find
it. Each test works in a schema of its own. The container never starts by
itself. Stop it with `docker stop syzygy-postgres`.

Windows CI runs these checks against a disposable PostgreSQL cluster. It
builds the tests first, then runs Cargo offline with
`SYZYGY_TEST_LOOPBACK_ONLY=1`. Provider HTTP and WebSocket requests are
restricted to loopback. Adapter tests use captured fixtures and local mock
servers. Live provider and web tests, the CEF integration test and long-running
performance probes are opt-in.

To check whether ChatGPT accepts the saved-delegate tool declarations, run
`cargo test -p syzygy --bin syzygy live_chatgpt_delegate_tools -- --ignored`.
This uses ChatGPT plan quota for a synthetic request. It sends no chat
history and runs no tools or delegates.

To check both coding harnesses with a signed-in account, set
`SYZYGY_WEB_SEARCH=hosted` and run
`cargo test -p syzygy --bin syzygy live_web_tools -- --ignored`.
This uses Codex by default. Set `SYZYGY_LIVE_WEB_PROVIDER=chatgpt` to use
the ChatGPT connection. The test uses plan quota, searches for Rust
documentation and fetches example.com from an empty workspace.

```text
python scripts/check-architecture.py
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
```

Check the browser host separately. The `cef` crate's `dox` feature skips its
native build, which a type check does not need.

```text
cargo fmt --manifest-path src/app/browser/Cargo.toml --check
cargo clippy --locked --manifest-path src/app/browser/Cargo.toml --features cef/dox -- -D warnings
```

Initial source copied from FCA commit `36212e98`.
