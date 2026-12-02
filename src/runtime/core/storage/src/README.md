# Native storage source

- `lib.rs` exposes stable content-derived catalog identities.
- `log.rs` defines the append-only log every runtime record lives in. A workspace holds conversations; each is a log whose first entry creates it with an optional parent and string metadata. Entries never change: each has an id unique in its conversation, a kind, metadata, a JSON body, and optionally the earlier entry it answers. An append writes one or more conversations atomically, joins entries that already landed, and fails with `Stale` if the conversation moved past the position the writer expected. Queries select entries by workspace, conversation, kind, id, metadata, parent, answer, position, and whether anything has answered them. Holds give exclusive use of a key until dropped or until the holder dies, and watches report changed conversations. `validate`, `plan` and `combine` decide an append from what a store found, so every store applies the same rules.
- `log/memory.rs` keeps a log in memory for tests and short-lived hosts.
- `conformance.rs` checks those guarantees against any log, so each adapter's tests can prove it keeps them.
- `timeline.rs` owns the sequenced append and reconciliation state machine.
- `chunks.rs` writes bounded content-addressed trees and verifies the payload on read.
- `fences.rs` orders document locks and retries only stale fence conditions.
- `leases.rs` bounds lease contention waits and checks expiry against the adapter's supplied clock.
- `notifications.rs` owns local commit versions and waits for a change without advancing durable cursors.
