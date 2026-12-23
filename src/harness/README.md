# Harnesses

The tools, prompts and context of the first-party coding harnesses, so a model
works in Syzygy as it does in the harness it was made for. The runtime holds no
tools or prompts; this crate does, outside it.

Each capability has one implementation. Each harness has a profile that offers
those capabilities under its own tool names and schemas, answers in its result
formats, and supplies its prompt and context blocks.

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
  WebFetch and WebSearch use separate, approved requests to the configured
  provider with the relevant hosted capability. They do not send chat history.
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

`codex` offers `exec_command`, `write_stdin`, `apply_patch`, `view_image` and
`request_user_input`. `codex/models.rs` says which instructions each model gets
and how it reaches these tools, from the catalog in Codex `rust-v0.179.0`.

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

The `tools` variant offers the tools at the top level, with the specs Codex
0.179 sends to gpt-5.5 and the result formats the Codex CLI used when captured.
`tests/fixtures/PROVENANCE.md` lists what still differs from its requests.

- A command still running at its yield becomes a numbered session.
- Output is cut from the middle with Codex's token markers.
- `apply_patch` is free-form with Codex's Lark grammar where the provider
  takes free-form tools. Elsewhere it is a function taking the patch as
  `input`.
- The instructions, the permission texts and the tool specs are vendored
  from [openai/codex](https://github.com/openai/codex) at `rust-v0.179.0`
  under the Apache License 2.0. See `third_party/codex/LICENSE` and `NOTICE`;
  the ported files say where they came from.
- The environment context follows the layout the CLI sent on the wire. Like
  Codex, it calls `pwsh` `powershell`.

### Code mode

The `code-mode` variants offer two tools, `exec` and `wait`. The model writes
JavaScript for `exec`, and the script calls the granted tools as
`tools.<name>()`. The descriptions, tool declarations, helpers and result
layout follow Codex. `tests/fixtures/PROVENANCE.md` lists the changes.

- Codex's own tools return objects to a script, as their declarations say. Any
  other tool returns its text. A tool that fails rejects with its message.
- `text`, `image`, `store`, `load`, `setTimeout`, `clearTimeout`,
  `yield_control`, `exit` and `ALL_TOOLS` work as Codex documents them.
- A script that yields, or outlasts its call, runs on. `wait` reads what it did
  since, or stops it.
- A script runs in a QuickJS runtime of its own, with no file system, network
  or modules. It can live two minutes, use 32 MiB of memory and call 128 tools,
  one after another.
- Yielded scripts and stored values belong to one workspace and conversation,
  and are lost when the process ends.
- A tool that asks the user or answers later ends the script.

These parts of Codex's code mode are missing: audio, generated images,
`notify`, deferred tools, and an image's `detail`. The model is not told of
them. Codex's collaboration mode text is not sent either, as it describes a
Plan mode that Syzygy does not have.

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
