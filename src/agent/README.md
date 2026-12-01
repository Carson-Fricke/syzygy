# Coding agent

The agent the Syzygy app runs. The runtime defines no agents or tools of its
own, so this crate supplies both for the app.

- `src/lib.rs` holds the agent's instructions and the list of tools it can call.
- `src/workspace.rs` lists, reads and edits files and runs commands inside the
  chat's workspace. The host approves each edit and command, and a failure that
  may have left an effect behind is reported as uncertain.
