# Native storage source

- `lib.rs` exposes stable content-derived catalog identities.
- `log.rs` defines the append-only log every runtime record lives in. A workspace holds conversations; each is a log whose first entry creates it with an optional parent and string metadata. Entries never change: each has an id unique in its conversation, a kind, metadata, a JSON body, and optionally the earlier entry it answers. An append writes one or more conversations atomically, joins entries that already landed, and fails with `Stale` if the conversation moved past the position the writer expected. Queries select entries by workspace, conversation, kind, id, metadata, parent, answer, position, and whether anything has answered them. `hold_in` and `append_held` bind a turn write to the owner in the workspace transaction. A lost guard rejects the commit with `Lost`. Holds give exclusive use of a key until dropped or until the holder dies, and watches report changed conversations. `validate`, `plan` and `combine` decide an append from what a store found, so every store applies the same rules.
- `log/memory.rs` keeps a log in memory for tests and short-lived hosts.
- `conformance.rs` checks those guarantees against any log, so each adapter's tests can prove it keeps them.
- `timeline.rs` retries appends after confirmed conflicts, checks unknown outcomes by reading back, and joins a retried event only when its immutable facts match.
- `notifications.rs` owns local commit versions and waits for a change without advancing durable cursors.
