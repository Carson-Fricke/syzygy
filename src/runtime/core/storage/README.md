# Native storage rules

Defines the append-only log every runtime record lives in, an in-memory log,
and the conformance check every log adapter runs. Also owns retried appends
that never replay an unknown outcome, exact-identity reconciliation, and local
projection files.

- `Cargo.toml` declares the storage library.
- `src/` contains durable identity and append contracts.
- `src/local_projection.rs` reads plain local projection files and replaces complete snapshots atomically.
