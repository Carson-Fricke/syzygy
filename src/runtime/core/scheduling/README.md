# Native work scheduling

Owns process-local ordering and capacity for durable references and decides
whether a claimed attempt should run or record an interruption. Storage
admission, renewable claims and actual attempts belong to the worker and its
persistence ports. The host supplies a stable work key for deduplication, a
resource key for mutual exclusion, and a tie-breaker for equal creation times.

- `Cargo.toml` declares the library.
- `src/` contains the ready queue.
- `tests/` verifies resource and retry ordering.
