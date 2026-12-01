# Native storage source

- `lib.rs` exposes stable content-derived catalog identities.
- `log.rs` defines a conversation's append-only log. The writer names each entry, the store numbers it, and an identical retry joins the first write. A writer that decided from what it read names the last entry it saw, so its append fails if anything landed since. `MemoryLog` keeps a log in memory for tests and short-lived hosts.
- `conformance.rs` checks those guarantees against any store, so each adapter's tests can prove it keeps them.
- `timeline.rs` owns the sequenced append and reconciliation state machine.
- `chunks.rs` writes bounded content-addressed trees and verifies the payload on read.
- `fences.rs` orders document locks and retries only stale fence conditions.
- `leases.rs` bounds lease contention waits and checks expiry against the adapter's supplied clock.
- `notifications.rs` owns local commit versions and waits for a change without advancing durable cursors.
