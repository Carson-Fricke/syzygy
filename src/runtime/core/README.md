# Runtime

The `runtime` Rust crate exposes the portable workflow graph,
contracts, provider projection, scheduling, tool policy, and storage
policies. The `engine::configuration` module resolves agent profiles. The
`contracts::model` module defines the provider contract, model messages, and
tool types, with the checks every completed reply passes. The `engine` module
keeps chats, sub-agents and workflow runs as conversations on the append-only
log that `storage` defines, and runs their turns: messages, tool calls with
asynchronous results, model requests with durable output and steering, provider
retries and continuations, context compaction into checkpoints, and workers that
recover turns that died. Sub-agents spawn within depth, children and budget
limits and complete on a text reply or through a checked completion; workflow
runs are ledgers a graph driver moves through the phases and routes of
host-registered definitions. The provider adapters use the model contracts and
the shared provider projection code for replay and streaming.
Enable the `postgres` feature for the PostgreSQL log, `files` for the log in
local files, `responses` for
ChatGPT subscriptions, `anthropic` for the Claude API, and `openrouter` for
OpenRouter. Hosts can select a profile independently for each agent.

The optional `workspace` feature exposes `runtime::workspace` for canonical paths,
bounded project files, YAML front matter and skill discovery. Profiles supply the
search order and presentation. Hosts can call `Resources::from_grants` with
an explicit profile factory to bind model grants, tools and summary overrides.
The [Plain profile](../../definitions/harness/plain/) does this for hosts that
supply their own instructions. Runtime crates and their test hosts remain
independent of the definition crates.
