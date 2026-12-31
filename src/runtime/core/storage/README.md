# Native storage rules

Defines the append-only log every runtime record lives in, an in-memory log,
and the conformance checks every log adapter runs. Also owns retried appends
that never replay an unknown outcome, exact-identity reconciliation, and local
projection files.

An append can depend on another conversation's newest position. Include a
`Write` for that conversation with `after: Some(position)` and `entries: &[]`.
Position zero requires the conversation to be absent. The log checks the
position atomically with the other writes, even when their entries already
exist. A mismatch fails the append with `Stale`. A check adds no entry,
result or notification.

The documentation of `src/log.rs` lists what every store guarantees. An
adapter's tests call `check_log` with one handle, `check_shared_log` with a
way to open more and `check_crash` with a process to kill. A store whose holds
can end before their holder does also calls `check_lost_hold`. Locks belong to
the store, since `append_held` checks the hold in the commit it guards.

`append_relaxed` is for streamed output, which the finished reply replaces. It
outlives the process but may be lost in a power failure. A store may make it
fully durable.

A `FileStore` keeps file bytes beside the log, once per workspace under
their SHA-256, and the ids providers gave a file when they uploaded it; it
forgets a file's uploads with the file. `MemoryFiles` keeps them in memory,
and `conformance::check_files` is the check every file store passes.

- `Cargo.toml` declares the storage library.
- `src/files.rs` defines the file store and keeps files in memory.
- `src/` contains durable identity and append contracts.
- `src/log/select.rs` answers a query from entry headers, and
  `src/log/feeds.rs` wakes a process's own watches, for stores that need them.
- `src/local_projection.rs` reads plain local projection files and replaces complete snapshots atomically.
