# Harnesses

The tools, prompts and context of the first-party coding harnesses, so a model
works in Syzygy as it does in the harness it was made for. The runtime holds no
tools or prompts; this crate does, outside it.

Each capability has one implementation. Each harness has a profile that offers
those capabilities under its own tool names and schemas, answers in its result
formats, and supplies its prompt and context blocks.

## Capabilities

- `workspace` resolves the paths a model names. Paths stay inside the chat's
  workspace, and `plain` drops the `\\?\` prefix of canonical Windows paths
  before a shell or model sees them.
- `approve` is how the host decides on each edit and command before it takes
  effect.
- `process` runs shell commands in one of three ways: to completion with a time
  limit, detached with the output in a file, or as a session that the model
  reads from and writes to while it runs.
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

`claude_code` offers Bash, Read, Write, Edit, Glob and Grep at the top level.
Their names, schemas and result texts follow Claude Code 2.1.347 as captured on
the wire.

- Bash runs in bash: Git Bash on Windows, never WSL. A detached command
  writes its output to a file that Read can open. When the command ends, a
  `<task-notification>` wakes the conversation.
- The profile offers Agent when delegation is granted. Its schema comes from
  the offline capture. The compiler restricts delegate names to the selection.

## Codex

`codex` offers `exec_command`, `write_stdin`, `apply_patch` and `view_image` at
the top level. They use the specs Codex 0.179 sends to gpt-5.5 and answer in
the formats the Codex CLI used when captured.

- A command still running at its yield becomes a numbered session.
- Output is cut from the middle with Codex's token markers.
- `apply_patch` is free-form with Codex's Lark grammar where the provider
  takes free-form tools. Elsewhere it is a function taking the patch as
  `input`.
- gpt-5.5's instructions, the permission texts and the tool specs are vendored
  from [openai/codex](https://github.com/openai/codex) at `rust-v0.179.0`
  under the Apache License 2.0. See `third_party/codex/LICENSE` and `NOTICE`;
  the ported files say where they came from.
- The environment context follows the layout the CLI sent on the wire.

The profile adds request_user_input for operator questions. The gpt-5.6
and gpt-6.x variants package the checked catalog behind exec and wait.
The QuickJS worker has a bounded lifetime, memory and stack. JavaScript
can call the granted tools and yield with yield_control(). Suspended
workers belong to one workspace and conversation and expire after two minutes.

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
The versioned Codex requests verify the developer prompt on both variants.
The DSH test compares core declarations and replays captured calls locally.
Capture is separate from automated tests and from runtime dispatch.
