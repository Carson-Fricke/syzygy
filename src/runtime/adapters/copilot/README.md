# GitHub Copilot adapter

`syzygy-adapter-copilot` signs in with GitHub's device flow and calls the
GitHub Copilot API with the account's GitHub OAuth token.

`syzygy login --provider github-copilot` requests a device code from
`https://github.com/login/device/code`, shows the verification link and code,
and polls `https://github.com/login/oauth/access_token`. After reading the
account identity from `https://api.github.com/user`, it stores the token and
account scope in Syzygy's own protected `copilot.grant` under `SYZYGY_HOME`.
`syzygy logout --provider github-copilot` removes only that grant.

Model discovery reads `GET https://api.githubcopilot.com/models` with
`Authorization: Bearer <token>`, `X-GitHub-Api-Version: 2026-06-01` and
`User-Agent: Syzygy/<version>`. Each model's `supported_endpoints` selects
its wire: `/v1/messages` uses the Messages codec, `/responses` the Responses
codec, and `/chat/completions` the Chat Completions codec. The model's
capabilities map limits, reasoning efforts, media types, structured output
and tool calls into Syzygy's support row.

Requests add Copilot's `Openai-Intent: conversation-edits`, per-turn
`x-initiator` (`agent` or `user`), optional `X-Interaction-Id` and
`Copilot-Vision-Request`, with `anthropic-version` and
`anthropic-beta: interleaved-thinking-2025-05-14` on the Messages wire.

The initial OAuth app client ID is the public device-flow client opencode
uses; replace it when Syzygy has its own GitHub OAuth app configured for
device flow.

Run the adapter tests with:

```sh
cargo test --locked -p syzygy-adapter-copilot
```
