# Runtime contract source

- `lib.rs` defines append-only output fragments and their standard channels.
- `message.rs` defines conversation messages: operator input and tool results coming in, and model replies going out, complete or interrupted. It also keeps the session directions FCA's envelopes still use.
- `model/` defines neutral model history and replies, and tool schemas and identities.
- `model/provider.rs` defines the provider contract: frames, classified errors, capabilities, replay scopes, and the checks every completed reply passes.
- `settlement.rs` defines exact tool correlation and derives which requests, jobs, children and workflows remain pending.
