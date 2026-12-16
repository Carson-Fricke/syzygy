# Native Syzygy contracts

Neutral types exchanged by the runtime's provider and session implementations.

- `Cargo.toml` declares the independent contracts crate.
- `src/` defines the provider contract, incremental model output, and scoped transcript settlement.

## Model outcomes and usage

Only `Frame::Completed` contains an actionable `ModelReply`. A normal text
answer can include a refusal. An explicit provider filter instead produces
`ProviderOutcome::Filtered`. An output limit produces `Truncated`. Neither
can authorize a tool call. Other errors produce `Failed` and carry a
separate retry classification. The engine also records host interruptions.

A reply or error may carry `TokenUsage`. Input includes cache reads and
writes, and output includes reasoning tokens. Breakdown fields describe
subsets. Missing counts stay absent, including in older logs. A reported
zero stays zero. A total can be derived when both input and output are
known. Each invocation has its own `model.end` entry, including retries.
Read that entry once per attempt to account for work.
