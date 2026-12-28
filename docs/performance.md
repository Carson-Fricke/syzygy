# Syzygy performance measurements

Measured on Windows with Rust 1.98.1 and the locked workspace test profile. The baseline was commit `7a5d9c7` plus the two Claude subscription edits already in the checkout. The comparison used the same synthetic inputs and separate build directories. Providers were scripts, a mock local executable, and loopback servers. The database probe used a local PostgreSQL test schema.

## Results

| Workload | Before (ms) | After (ms) | Before / after |
|---|---:|---:|---:|
| Scripted chat, four tools and final answer | 110.461 | 70.304 | 1.57x |
| Markdown, 80 cumulative updates | 637.772 | 31.588 | 20.19x |
| Sidebar, 100 saved chats | 38.234 | 2.158 | 17.71x |
| Transcript, 4,000 inputs and acknowledgements | 456.898 | 19.713 | 23.18x |
| Local account grant, 20 requests | 30.183 | 1.216 | 24.81x |
| Codex continuation, 1,000 initial items | 34.001 | 20.700 | 1.64x |
| PostgreSQL, 1 entry per transaction | 9.416 | 4.889 | 1.93x |
| PostgreSQL, 8 entries per transaction | 19.014 | 5.362 | 3.55x |
| PostgreSQL, 64 entries per transaction | 92.552 | 8.417 | 11.00x |
| MCP, 16 loopback calls combined | 59.995 | 26.732 | 2.24x |
| Grep, first 250 hits in 100,000 matching lines | 243.670 | 1.145 | 212.78x |
| UTF-8 read, 10 lines near start of 100,000 | 9.760 | 0.329 | 29.67x |
| HTTP, 100 sequential loopback requests | 0.576 | 0.259 | 2.22x |
| Source chat after one append, 4,000 messages | 56.280 | 0.290 | 193.94x |
| Fork after one append, 4,000 inherited messages | 57.636 | 0.128 | 448.88x |
| Event replay, 16 audits of 256 KiB each | 2.929 | 1.171 | 2.50x |
| Workflow view after steering, 60 updates | 0.553 | 0.257 | 2.15x |

Each cell is the median of three runs. Each run reports its own median, except for the 16-call MCP sequence, which reports the total. Runs were paired by workload, alternating which version ran first. The ratio divides the unrounded times. The scripted chat is the broadest measurement. It drives five model requests and four local Glob calls per turn over seven consecutive turns. It excludes network inference and GUI painting. The smaller benchmarks isolate work that can happen repeatedly within a turn. Their speedups do not add together.

## Work avoided

| Counter | Before | After |
|---|---:|---:|
| Rows returned for the last source activity read | 4,019 | 1 |
| Rows returned for the last fork activity read | 4,023 | 1 |
| Rows returned for the last workflow view | 71 | 8 |
| Bytes in event bodies with 16 large request audits | 4,214,834 | 19,980 |
| Account service launches for 20 grants | 20 | 1 |
| TCP connections for 100 HTTP requests | 100 | 1 |
| MCP initializations for 16 tool calls | 16 | 1 |

The activity probe appends a new event before every check and excludes the first check from the median. The workflow probe steers the run before reading it and times the final 30 of 60 reads. The row counts measure entries returned by an instrumented memory log. Each view also looks up the conversation's revision, which returns no entries. They do not count database pages, rows examined internally, or SQL round trips. The audit bytes moved to content-addressed storage and still count toward total storage.

## Architecture and tradeoffs

1. **Transcript and tools.** Incremental transcript indexes replace repeated scans. The sidebar reads opening messages and latest workspace facts in batches. Searches stop at the requested page when the result contract allows it. Ordinary UTF-8 reads can stop at the requested window. Reads that establish a file version still observe every byte, and writes recheck that version. An account store can keep one local account service warm for 120 idle seconds and five minutes at most, and replaces it when the saved sign-in changes. Each request still obtains and validates a fresh grant.
2. **Engine.** A common bounded projection reads a log revision and applies only the suffix for state and workflow ledgers. Each view and the immutable fork prefix cache retain up to 32 keys. Entries are reconstructed after eviction or restart. Lifecycle reads skip budget and configuration hydration. Readiness and Stop traverse execution children without walking independent forks. With a file store, new audits of at least 4 KiB use the existing file lifecycle. `Engine::request_audit` reads both formats. Existing inline entries remain unchanged. No schema migration is required.
3. **Provider requests.** The adapters share HTTP I/O and reuse connections. Responses clients are scoped by backend, account, model and chat. The native path reuses the parsed request and still checks the entire acknowledged prefix. Text-only requests share serialization for digest and token estimation. Media can require a second encoding. Static tool declarations and indexed model catalogs are reused while dynamic permissions and session state stay local.
4. **Desktop.** Tab, notification and child reads are coalesced off the UI thread. Initial window setup and ordered local worker recovery and completion still use synchronous reads. Markdown reuses stable blocks, with full parsing for global references and nonstandard fences. Visible and working transcripts stay resident, plus up to eight inactive ones. The Markdown cache holds up to 64 entries. Completed interactive shell sessions are limited to 16 for up to five minutes. No frame-rate or peak-memory measurement was made.
5. **Storage and integrations.** PostgreSQL batches ordered locks and inserts, reuses prepared statements within each connection, and preserves position checks and reconciliation. Each run can retain eight idle MCP sessions for up to 60 seconds. Session reuse checks the conversation, workspace, server definition and authorization. If the server has forgotten a reused session, the call runs once in a new one. Tool approval still applies to each call.

## Repeat the measurements

Run from the repository root after installing the normal build prerequisites and populating Cargo's offline cache. Provide a loopback `SYZYGY_TEST_DATABASE_URL` through the environment or the repository's local `.env`. Use `-NoPostgres` to omit that probe. All tests use the `perf_probe` filter. Other ignored tests can use real accounts.

```powershell
.\scripts\benchmark.ps1
```

The original revision predates the fixtures. For the matching baseline, use the local baseline patch from the review bundle in an isolated checkout. It contains the starting edits, the same test inputs, a desktop test module hook and the older Markdown and MCP call sites. The patch applies to the starting revision only.

```powershell
git worktree add --detach target/perf-reference 7a5d9c7
$patch = (Resolve-Path target/performance/baseline-7a5d9c7.patch).Path
git -C target/perf-reference apply $patch
.\scripts\benchmark.ps1 -Root target/perf-reference -TargetDir target/bench-reference
```

Use separate target directories and run one build at a time for timing comparisons. Test profile timings are machine-specific. Loopback measurements cannot establish live provider time to first token, real service throughput, or release-build latency.
