# Coding agent

The agent the Syzygy app runs. The runtime defines no agents or tools of its
own; the [harness crate](../harness/) holds the first-party harnesses, and this
crate picks one for each chat's model.

- `Harness::for_model` gives Claude models Claude Code's harness (including
  `anthropic/` models on OpenRouter) and every other model Codex's.
- `Harness::instructions` is the system prompt, or Codex's first developer
  message.
- `Harness::context` is what a new chat opens with before its first prompt.
  For Claude Code, that is the environment block. For Codex, it is the
  permissions message and the environment context. The app delivers them as
  instructions, so they reach the model after the system prompt.
- `Harness::tools` builds the chat's tools at the top level, under the
  harness's own names. The host approves each edit and command. A provider
  without free-form tools gets Codex's `apply_patch` as a function that takes
  the patch as `input`.
- `Harness::advertised` gives the tools as a model is offered them.
