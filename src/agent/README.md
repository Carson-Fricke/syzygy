# Coding agent

The agent the Syzygy app runs. The runtime defines no agents or tools of its
own, so this crate supplies both for the app.

- `src/lib.rs` holds the agent's instructions and its tools, as the
  conversation engine's `ToolSet` for a chat's workspace.
- `src/workspace.rs` lists, reads and edits files and runs commands inside the
  chat's workspace. The engine checks each call's arguments against the tool's
  schema before it runs. The host approves each edit and command, and a
  failure that may have left an effect behind is reported with an unknown
  outcome, so the model checks before trying again. Each edit that changes a
  file reports the change with its unified diff, and each command that ran
  reports its arguments, exit code and output, also when it was stopped at a
  limit; the log keeps them beside the call.
- `src/diff.rs` writes those diffs: three lines of context, and the fewest
  removed and added lines for a change of up to about a million line pairs.
