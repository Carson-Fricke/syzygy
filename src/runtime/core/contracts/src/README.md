# Runtime contract source

- `lib.rs` defines append-only output fragments and their standard channels.
- `message.rs` defines conversation messages: operator input and tool results coming in, and model replies going out, complete or interrupted. It also keeps the session directions FCA's envelopes still use.
- `session.rs` defines FCA's session messages in the exact JSON shape FCA stores, with FCA's validation rules and wording. FCA's Python message classes hold these values. The frozen fixture in `tests/fca_session_messages.json` was captured from FCA's own classes.
- `model/` defines neutral model history and replies, and tool schemas and identities.
- `model/provider.rs` defines the provider contract: frames, classified errors, capabilities, replay scopes, and the checks every completed reply passes.
- `settlement.rs` defines exact tool correlation and derives which requests, jobs, children and workflows remain pending.
