# Runtime contract source

- `lib.rs` defines append-only output fragments and their standard channels.
- `session.rs` defines the session messages conversations hold, in the exact JSON shape FCA stores, with FCA's validation rules and wording: each message's identity, the direction it travels (incoming, outgoing or an instruction), its content and its position. The conversation engine and FCA's Python message classes hold these values. The frozen fixture in `tests/fca_session_messages.json` was captured from FCA's own classes.
- `model/` defines neutral model history and replies, and tool schemas and identities.
- `model/results.rs` defines the parts messages and tool results carry (`Part`: text, images, documents, stored files by reference and JSON), tool results (`ToolOutput`: parts and a failure flag) and the normalized effects of a call (`ToolEffect`).
- `model/files.rs` defines how a request's provider reads stored files and remembers its uploads of them (`Files`).
- `model/provider.rs` defines the provider contract: frames, classified errors, capabilities, replay scopes, and the checks every completed reply passes.
- `settlement.rs` defines exact tool correlation and derives which requests remain pending; it also records which jobs, children and workflows started and finished.
