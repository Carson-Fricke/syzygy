# Native Syzygy contracts

Neutral types exchanged by the runtime's provider and session implementations.

- `Cargo.toml` declares the independent contracts crate.
- `src/` defines the provider contract, incremental model output, and scoped transcript settlement.

## Tool results and effects

Every provider receives a tool's result as one `ToolOutput`: its text, image
and structured JSON parts in order, and whether the call failed. Each adapter
maps it onto its own wire; one whose results take only text reads it with
`ToolOutput::to_text`. A `ToolEffect` is what a call did, the same for every
provider's tools: a file change with its unified diff, a command with its exit
code and output, or the plan as the call left it. The engine keeps effects in
the log beside the call, and no model reads them.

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
