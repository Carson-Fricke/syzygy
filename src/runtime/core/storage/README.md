# Native storage rules

Defines the append-only log every runtime record lives in, an in-memory log,
and the conformance check every log adapter runs. Also owns bounded append,
definite-conflict retry, and exact-identity reconciliation over the
transactional catalogs hosts still keep; the storage adapter executes each
prepared attempt against its database.

- `Cargo.toml` declares the storage library.
- `src/` contains durable identity and append contracts.
- `src/local_projection.rs` reads plain local projection files and replaces complete snapshots atomically.
