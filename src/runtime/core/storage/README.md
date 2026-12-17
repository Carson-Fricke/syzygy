# Native storage rules

Defines the append-only log every runtime record lives in, an in-memory log,
and the conformance check every log adapter runs. Also owns retried appends
that never replay an unknown outcome, exact-identity reconciliation, and local
projection files.

An append can depend on another conversation's newest position. Include a
`Write` for that conversation with `after: Some(position)` and `entries: &[]`.
Position zero requires the conversation to be absent. The log checks the
position atomically with the other writes, even when their entries already
exist. A mismatch fails the append with `Stale`. A check adds no entry,
result or notification.

A `FileStore` keeps file bytes beside the log, once per workspace under
their SHA-256, and the ids providers gave a file when they uploaded it; it
forgets a file's uploads with the file. `MemoryFiles` keeps them in memory,
and `conformance::check_files` is the check every file store passes.

- `Cargo.toml` declares the storage library.
- `src/files.rs` defines the file store and keeps files in memory.
- `src/` contains durable identity and append contracts.
- `src/local_projection.rs` reads plain local projection files and replaces complete snapshots atomically.
