# Harnesses

Each profile supplies prompts, tool names, schemas and result formats.
[Local tools](../tools/) implement the capabilities once for all profiles.
The runtime's [workspace module](../../runtime/core/src/workspace.rs)
resolves paths and reads instructions and skills. Each profile chooses
search roots, precedence and how to present those files.
[Plain](plain/) is independently usable by hosts supplying their own tools.

## Capabilities

- `workspace` resolves the paths a model names. Paths stay inside the chat's
  workspace, links included, and `plain` drops the `\\?\` prefix of canonical
  Windows paths before a shell or model sees them.
- `approve` is how the host decides on each edit and command before it takes
  effect.
- `shell` is the port the command tools run through: `Shell::run` to completion
  with a time limit, `Shell::background` detached with the output in a file, and
  `Shell::open` as a session that the model then reads from and writes to with
  `Shell::poll`. A host can supply its own.
- `process` runs them on this computer, as `LocalShell`. `Interpreter` is the
  program that reads a command line: bash, or PowerShell.
  - A process that outlives its call is an engine job held by its runner. The
    runner takes the log's hold on `job:<id>` before recording the start, and
    records how the process ended.
  - `LocalShell::sweep` records as failed every started shell job whose hold
    anyone can take, since its runner is gone. The app sweeps when it starts.
  - Jobs of other kinds stay their submitter's to reconcile.
- `files` and `search` read, write, edit, glob and grep as Claude Code does.
- `patch` is Codex's `apply_patch`: its format, parser, matcher and applier.
- `diff` writes the unified diffs that edits and patches record in the log.

## Claude Code

The [reference settings](tests/fixtures/claude-2.1.347/settings.json) pin
the scope used with Claude Code 2.1.347. They disable JavaScript workflows,
ScheduleWakeup and NotebookEdit, deny remote isolation, and refuse inbound
cross-session messages. The Agent schema still includes remote isolation.
Calls requesting it receive a denial. Ordinary file and shell grants still
allow access to notebook files.

Syzygy runs the profile locally. Neither the app nor CI launches Claude Code.
Native Syzygy workflows remain responsible for deterministic orchestration.

### Tool grants and context

- Codex, DSH and Claude Code omit the runtime's periodic context estimates
  from their requests. The capacity threshold still triggers checkpoints.
  Claude Code uses the [captured model conventions](tests/fixtures/PROVENANCE.md)
  for its token countdown. The plain profile keeps the runtime estimates.
- The default Claude coding chat uses Bash, Read, Write, Edit, Glob, Grep,
  Agent, ListAgents, ReportFindings, Skill and ToolSearch. The twelfth
  opening declaration is the deferred tool placeholder. Explicit tool and
  delegate choices constrain a chat's catalog.
- Bash uses Git Bash on Windows. Read can open task output, large text files
  and PDF ranges of 1 to 20 pages. Page rendering needs Poppler's `pdftoppm`
  on PATH. Whole PDFs can be supplied directly.
- Project instructions come from `CLAUDE.md`, `.claude/CLAUDE.md` and
  `CLAUDE.local.md` with a fallback to `AGENTS.md` and `.claude/AGENTS.md`.
  Read activates matching rules and nested instructions once. Project memory
  lives in `.claude/memory/MEMORY.md` and is capped at 200 lines and 25 KB.
- The app provides local skill instructions. A project can supply
  `.claude/commands/*.md` and `.claude/skills/*/SKILL.md`, and the chat
  can select saved skills. The handler substitutes arguments when invoked.
- ToolSearch resolves names against the recorded offer. An explicit
  selection preserves request order. Keyword search ranks names and
  descriptions. The adapter includes selected schemas in later requests.

### Local execution

- Default Claude chats have general-purpose, claude, Explore, Plan and
  statusline-setup delegates. Explore and Plan are read-only. The fork
  option shares the history visible to the requesting model and stays on
  that model. It inherits no pending executions. An explicit delegate list
  limits the available roles. Model and effort overrides use the configured
  provider and host policy.
- Background agents start as soon as their launch commits. The parent
  receives a receipt, then a completion notification. Foreground calls
  wait for their result. ListAgents shows active children. SendMessage
  delivers progress to the parent, steers a live child or reopens a completed
  or failed child in a new term. Cancellation is final. Messaging stays
  within the owning chat.
- EnterWorktree and ExitWorktree switch the chat's recorded workspace.
  A named checkout starts from HEAD. Existing checkouts must be registered
  with Git and inside the workspace. Removal is limited to a worktree the
  session created. Agent worktrees remain available for inspection.
- Monitor streams command output lines or WebSocket events. TaskStop
  addresses a local child or a background job of the requesting conversation.
  WebFetch uses a provider-hosted request when supported. Otherwise the
  app's approved public URL reader returns Markdown for the calling model
  to interpret. WebSearch uses the same approved search handler as Codex.
  Neither request includes conversation history.
- CronCreate, CronList and CronDelete use the runtime scheduler. A running
  app enqueues prompts for the owning chat on local-time minute boundaries.
  Missed firings coalesce. Durable jobs survive restart in the Syzygy log.
  Session jobs expire with the process. The model runs when the chat is
  driven. A closed app does not run jobs or wake the machine.
- An inline summary uses the original declarations and excludes pending
  input. The engine rejects summary tool calls. When replay exceeds the
  context budget, it falls back to the compact transcript representation.
  The app projects visible messages, calls and results to JSONL for
  background agents and checkpoint references in the system temporary
  directory under `syzygy/tasks`. These files may contain project data.
  The durable log remains the source of conversation history.

### Verification scope

[Restricted captures](tests/fixtures/claude-2.1.347/restricted.json) cover
the 12 opening declarations and all 10 loaded schemas. Conversation tests
exercise foreground and background handoffs, concurrent work, cancellation,
agent resumption, file isolation, checkpoint replay and excluded tools.
These are specific Messages comparisons. Host permissions, identifiers,
skill bodies, memory locations, keyword ranking, scheduling times, token
estimation, failure recovery and provider results can differ. These tests
do not establish HTTP identity or every model and platform combination.

## Codex

The Codex profile uses App Server `0.180.0-alpha.5` as its conversation
reference. The base prompts and model routing in `codex/models.rs` retain the
`rust-v0.179.0` catalog pin. The newer captures cover nine model openings
and full exchanges for two representative models. See [fixture provenance](tests/fixtures/PROVENANCE.md)
and the Apache 2.0 license and notices in [the shared notices](../third_party/codex/).

| Models | Variant |
| --- | --- |
| gpt-6.3-astra | `code-mode/gpt-6.3-astra` |
| gpt-6.2-sol, gpt-6.2-astra | `code-mode/gpt-6.2` |
| gpt-6.1-sol | `code-mode/gpt-6.1-sol` |
| gpt-6-astra, gpt-6.1-terra | `code-mode/gpt-6-astra` |
| gpt-6-sol, and any gpt-6 name not listed | `code-mode/gpt-6-sol` |
| gpt-6-luna | `code-mode/gpt-6-luna` |
| gpt-5.6-sol, gpt-5.6-terra, gpt-5.6-luna, and any other gpt-5.6 name | `code-mode` |
| gpt-5.5, and any model Codex does not know | `tools` |

A longer name takes the row of the longest listed name it starts with, as in
Codex. Two hidden models, gpt-daybreak-blue-latest and codex-auto-review, share
the gpt-5.6 row.

### Instructions and grants

The profile reads global instruction files in `CODEX_HOME` (default
`~/.codex`) and combines project rules from the Git root through the working
directory, up to 32 KiB of project text. In each directory a nonempty
`AGENTS.override.md` takes precedence over `AGENTS.md`. Outside a repository,
only the working directory supplies project rules.

The skill index combines `CODEX_HOME/skills`, `~/.agents/skills`,
`.agents/skills` in the project directories and the chat's saved skills.
Later entries win by name. The model sees the index first and requests
a body with `read_skill`. Filesystem discovery needs read or command access.

Select **Plan mode (read only)** in tool grants to allow inspection,
questions and `update_plan` while removing command, edit, delegation,
application and hosted tools from the effective catalog. Turning it off
restores the underlying grants.

### Local tools and workers

The `tools` variant calls granted tools directly. Code mode uses a script
for workspace operations. Both use the same command and patch handlers.

- A command still running at yield becomes a numbered session. `tty` uses a
  pseudo-terminal. `write_stdin` continues either kind of session. Output is
  cut from the middle with token markers. Escalation requests go through
  the command approval gate. Prefix hints never create persistent approvals.
- `apply_patch` uses Codex's Lark grammar on providers supporting free-form
  tools and a JSON `input` field elsewhere.
- The built-in Codex worker can delegate recursively within the remaining
  budget. The harness checks for three active workers across a chat before
  spawning or reopening a task. Explicit tool lists still allow delegation.
  Setting `delegation_budget` to zero disables built-in workers. An explicit
  delegate list replaces them. Full-history forks inherit the model and effort.
  Fresh tasks can select another permitted model on the same account.
- Task names, messages, checkpoints and follow-ups use the conversation journal.
  A task can address its parent or children by canonical path. An interrupt
  ends the current turn. A follow-up can reopen it with the same history.
- GPT-5.6 exposes the script entry points under `functions`. GPT-6 adds
  `clock` and `collaboration`. GPT-6.2 and GPT-6.3 can also send an
  asynchronous operator message. A
  question or operator message appears in the transcript while work continues.
  Reply by sending ordinary chat input. The direct tool variant retains the
  synchronous question tool. In Plan mode, scripts can also use the deferred
  `message_user__request_user_input` tool to wait for an operator answer.

### Code mode

`functions.exec` runs JavaScript in a fresh QuickJS runtime with no direct
filesystem, network or module access. A script can run for two minutes,
use 32 MiB and call up to 128 tools serially via `tools.<name>()`.
`functions.wait` collects subsequent output or stops a yielded cell.
Stored values and running cells belong to the conversation and workspace
until the process exits. Text and image items keep their order. `notify`
sends progress to the host and includes it in the cell output.

`ALL_TOOLS` lists granted nested tools, including deferred goal methods
when available. Goal state lives in chat attributes. Budget and elapsed
time are computed from logged usage when the goal is checked. A goal
does not independently schedule turns.

### Web search and MCP

Codex `search_web` and Claude Code `WebSearch` use the same permission
check and backend selection. Automatic selection prefers `EXA_API_KEY`,
then `TAVILY_API_KEY`, then hosted search. Set `SYZYGY_WEB_SEARCH` to
`exa`, `tavily` or `hosted` to pin a backend. Use either `allowed_domains`
or `blocked_domains` for a query. A domain-restricted provider grant cannot
be combined with a second search grant.

Both profiles use the same MCP client. To configure tools and resources,
put an optional `mcp.json` in the Syzygy accounts directory. For example

```json
{
  "docs": {"command":"C:\\Tools\\docs-server.exe","args":["--stdio"]},
  "tracker": {
    "url":"https://mcp.example.org/mcp",
    "bearer_token_env":"TRACKER_TOKEN",
    "allowed_tools":["find_issue"]
  }
}
```

Use a trusted absolute executable path or a Streamable HTTP URL. HTTP
without TLS is restricted to loopback. Set `allowed_tools` per server to
restrict discovery and invocation. An empty list allows only resources.
Omitting the list allows all tools on that server. Tokens are read from
the named environment variable.

The command grant and approval policy apply to resource access,
`list_mcp_tools` and `call_mcp_tool`. Supply the server name, tool name
and an `arguments` object to invoke a tool. Each call negotiates a session,
executes the request and closes the process or HTTP session. The client
limits responses to 4 MiB and applies a 15-second timeout to a stdio
exchange or an HTTP request. Paginate with a server name and its cursor.

The captures document which parts of the App Server contract are tested.
Differences include QuickJS execution, operator reply formatting, remote
integrations and host-specific metadata.

## DSH and Plain

The DSH headless profile uses the dsh-v0.3.0-rc.3 base prompt and a subset of
its captured tools over the local file and command implementations. See
tests/fixtures/PROVENANCE.md for exclusions and the capture procedure.

Plain has no base prompt and supplies no native tools. The compiler composes
the granted system capabilities with the agent's application and engine tools.

## Tests

See `tests/fixtures/PROVENANCE.md` for pinned releases and capture scope.
The original captures are frozen. The versioned Claude fixture supplies
the working prompt and the seven declarations, including field descriptions.
The Codex tests compare every model's instructions with the hashes in the
pinned catalog, and code mode with the pinned source and a labelled capture.
The DSH test compares core declarations and replays captured calls locally.
Capture is separate from automated tests and from runtime dispatch.
