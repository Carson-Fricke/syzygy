# Syzygy architecture audit

This historical audit covers the earlier working tree described below. See the [follow-up review](architecture-review.md) for the current changes and remaining findings.

**8.7/10 overall. Ontology conformance passes in the reviewed paths. The 9/10 benchmark is unmet.**

This is a review of the local working tree against `c2f2296`, including concurrent desktop work in `8df2862` and local changes to the factory and provider response validation. I compared the implementation to the unchanged [ownership contract](../ONTOLOGY.md). This review samples behavior and inventories paths and direct crate dependencies. It is a single review. It does not represent two independent factory verdicts.

## Findings in priority order

1. **Git and storage have separate commit points.** [Creation](../src/definitions/tools/worktree.rs#L59) records the target before the mutation. A crash before the receipt can still leave an unclaimed checkout. [Recovery](../src/runtime/core/engine/src/turn/recovery.rs#L28) reports the intended operation and target instead of blindly replaying it. [Removal](../src/definitions/tools/worktree.rs#L244) persists a valid return directory first. The remaining case is a checkout or branch requiring reconciliation after an interruption or an external Git change. This is a source-based risk. The application cannot establish what every external process is doing.
2. **The storage port is broad.** [Log](../src/runtime/core/storage/src/log.rs#L383) combines queries, notification, transactional appends, locks and removal. Introduce a narrower port when an actual read-only consumer can use it independently. Keep coordinated writes and locks together.
3. **Several high-traffic modules still mix responsibilities.** [Conversations](../src/runtime/core/engine/src/conversations.rs) combines lifecycle, delivery and reads. [Model](../src/runtime/core/engine/src/model.rs) combines streaming with persisted failure representation. [Tools](../src/runtime/core/engine/src/tools.rs) combines registration, dispatch and receipt encoding. Their next substantive changes should isolate the affected responsibility.
4. **Local skills can override the bundled rubric.** The [catalog](../src/app/src/catalog.rs#L285) and [factory](../src/app/tests/unit/factory.rs#L263) deliberately honor that choice. The installed copies on the reviewed machine point to the same source as the bundled rubric. Another installation can use a different rubric. Comparing scores across machines requires the same skill revision.

## Scorecard

I used the [seven-dimension skill](../src/app/definitions/skills/codebase-architecture-review.md) and weighted all dimensions equally. The sum is 61 out of 70. The previous 8.0 used six dimensions. The same six now average 8.67.

| Dimension | /10 | Evidence |
| --- | ---: | --- |
| Interface clarity | 8.5 | One retry disposition drives both hosts. Worktree removal still depends on a filesystem and a log that commit independently. |
| Implementation readability | 8.5 | Four large modules now separate planning, execution and projection. Delivery and tool dispatch still take substantial tracing. |
| Duplicate logic | 9 | Shared retry policy, Git operations, PDF rendering and web execution each have a single implementation. |
| Dependency inversion | 9 | The engine consumes normalized failures and generic tool intents. Providers and profiles supply their own conventions. |
| Interface segregation | 8 | Process callers use narrower ports. Storage clients still share a large interface. |
| Dead code | 9 | The application, exported bindings, registered tools and independently usable adapters account for the reviewed entry points. No confirmed dead path surfaced in the sample. |
| Ontology adherence | 9 | Each sampled behavior has an explicit owner, including execution behind profile declarations. Direct dependencies meet the declared rules. |

## Ownership checks

| Responsibility | Evidence |
| --- | --- |
| Retry and continuation | [Session policy](../src/runtime/core/sessions/src/lib.rs#L101) chooses the disposition for both [replies](../src/runtime/core/engine/src/model/outcome.rs#L146) and [summaries](../src/runtime/core/engine/src/compaction/summary.rs#L69). The engine records it. The [app](../src/app/src/chats/drive.rs#L116) and [worker](../src/runtime/core/engine/src/worker.rs) follow the schedule. An invalid request blocks with or without a status. Temporary failures can retry. Empty or truncated summaries preserve history. |
| Worktree isolation | [Claude conventions](../src/definitions/harness/claude_code/worktree.rs) supply names, settings and presentation. [Delegation](../src/definitions/harness/claude_code/delegation.rs#L28) and interactive calls use the same [shared operations](../src/definitions/tools/worktree.rs). [Runtime configuration](../src/runtime/core/engine/src/configuration/journal/tools.rs#L109) owns persisted workspace changes. |
| File and command operations | [PDF rendering](../src/definitions/tools/pdf.rs) uses authorized bytes, bounded output and the cancellable process runner. [Claude presentation](../src/definitions/harness/claude_code/pages.rs) owns range syntax, messages and image parts. [Process output](../src/definitions/tools/process/output.rs) manages local report files. |
| Web search, fetch and browser | [Profiles](../src/definitions/harness/profiles/web.rs) own declarations and routing. [Shared tools](../src/definitions/tools/web.rs) own effects, validation, approval and execution. |

## Size and verification

The inventory contains 73 files over 500 lines. These include 41 Rust files outside test directories, one C++ file, 22 Rust files under test directories, seven JSON fixtures, the README and the lockfile. I excluded binary files and included untracked source. The four entry modules changed as follows.

| Module | Previous lines | Current lines |
| --- | ---: | ---: |
| [Typed reads](../src/runtime/core/engine/src/read.rs) | 1,566 | 390 |
| [Compaction](../src/runtime/core/engine/src/compaction.rs) | 1,206 | 430 |
| [Workflow driver](../src/runtime/core/engine/src/workflows/driver.rs) | 1,195 | 285 |
| [Configuration journal](../src/runtime/core/engine/src/configuration/journal.rs) | 1,051 | 474 |

These counts measure entry module size. Most of the implementation now lives in the focused submodules.

Formatting, workspace Clippy with warnings denied, and the dependency check passed. The all-feature workspace run passed 704 tests with 19 ignored. The Python evaluation executable initially lacked its DLL. It passed separately with the installed Python directory on PATH, bringing the total to 705. Three documentation targets lost a shared engine build artifact during concurrent builds. A separate all-feature documentation run passed for all 23 targets.

[Codex](../src/app/tests/unit/codex.rs#L303) and [Claude Code](../src/app/tests/unit/chats.rs#L47) request checks exercise the model-facing contracts. The ownership migrations preserve the offered tool names, descriptions, schemas and captured fixtures. Concurrent changes to validation of completed replies are separate from this work. The checks cover recorded scenarios, with no live account traffic or claim of exhaustive parity. The [worktree tests](../src/app/tests/unit/chats.rs#L1852) exercise delegated isolation, a Git round trip and refusal to remove an active hook checkout even with discard enabled. Non-Git support is limited to one authorized command per hook and an isolated directory inside the original workspace. Git uses the locally recorded remote default in `fresh` mode, falling back to HEAD when absent. The `head` option always selects the local HEAD. No remote fetch runs during checkout.

Consumers of the old web registration function should use `syzygy_harness::profiles::web::register`. Raw `SessionPolicy` callers should match the typed `Recovery` returned by `provider_recovery`. The public read interface and persisted representations remain compatible.

The [direct dependency check](../scripts/check-architecture.py) covers 24 crates. A separate local inventory found an unambiguous owner for every file. FCA at `ee6f2e9e` still pins `15480863`. I inspected the consumer sources and did not change the pin or build FCA.

## Enforcement options

Keep the existing dependency check. If recurring violations justify additional tooling, start with advisory diagnostics on changed code. A Rust syntax tree can identify direct subprocess and filesystem calls in profile implementations. A compiler lint can resolve imports and aliases more accurately. Exclude test code and distinguish permitted project discovery from file operations. Captured request comparisons protect provider-visible declarations and serialization. Reviewers should trace one behavior through all consumers to catch duplicate policy decisions. No new CI gate was added.
