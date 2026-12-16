# Claude Code subscription adapter

Syzygy runs the installed Claude Code executable for each model step. Claude
Code handles sign-in, credential refresh, model selection, and the Messages
HTTP connection. Sign in with your Claude account and start a chat.

```sh
claude auth login
syzygy chat --provider claude-code --model sonnet
```

Embedders can enable the `claude-code` feature and use
`runtime::claude_code::ClaudeCode`. `ClaudeCode::new` reads
`claude auth status`, and the provider's `connection()` identifies the
organization and email it reports. Save that value with the chat and compare
it when reopening the provider. Each request checks the signed-in account again. Agent profiles accept `provider: "claude-code"`, a model
ID or alias, and an optional `reasoning_effort`.
[Claude Code authentication](https://code.claude.com/docs/en/authentication)

Syzygy advertises the host's JSON function tools through a loopback MCP
server. The server supplies schemas. The runtime claims and executes tool
calls against its durable log. Each CLI process runs in a temporary
directory with built-in tools disabled. A subsequent model step reconstructs
the native assistant blocks and settled tool results from the log. It
can resume after the host restarts.

The adapter merges cumulative usage updates from the CLI. Normalized input
tokens include cache reads and writes. When the provider stops at a token
limit or refuses a response, the adapter returns `ErrorKind::Truncated` or
`ErrorKind::Filtered` with the reported usage. Any tool calls in that response
remain ineligible for dispatch.

## Wire verification

The reference fixture comes from Claude Code **2.1.333** using a disposable
subscription profile and a loopback Messages endpoint. The CLI requests a tool
and reads its result in a single session. The comparison runs the same exchange
through the public Rust provider, reopening it between requests.

The check compares the HTTP method and path, bearer, version, beta and content
type headers, host instructions, reasoning effort, tool schema, and ordered
conversation blocks. It also checks the thinking block and signature on replay,
the tool ID and arguments, and both streamed text deltas. The
comparison excludes generated system and account reminders, session metadata
and message cache placement. On tool-result replay the CLI adds one text block,
`Continue from where you left off.` The test explicitly checks that difference.

With the pinned executable on `PATH`, run these commands from the repository
root. Use `--claude PATH` to select a specific executable.

```sh
cargo test --locked -p syzygy-adapter-claude-code
python src/runtime/adapters/claude-code/tests/capture_claude.py --check
```

The Rust suite reads the saved CLI stream frames offline. The Python check
recaptures both requests, checks the saved fixture, and builds and runs the
Rust comparison. Running the script without `--check` regenerates the fixture.
