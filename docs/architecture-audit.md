# Syzygy architecture audit

**Conformance fails. Architecture score 8.0/10 against a 9/10 benchmark.** The package boundaries pass the structural checks. The cases below concern which component actually makes a decision or performs an operation.

Reviewed the working tree based on `7e00df9`, including staged, unstaged and untracked source and concurrent edits. [The ontology](../ONTOLOGY.md) is a new contract requested for this repository. There was no committed predecessor. The evidence below covers representative end-to-end paths, with a full inventory of paths and local production crate dependencies. This is a repository audit, independent of the factory's change-scoped reviews.

## Findings in priority order

### 1. A provider failure can be both scheduled and failed

**Owners** — [execution policies](../ONTOLOGY.md#execution-policies) decide recovery. The engine journals that decision. The host drives it.

- [SessionPolicy::provider_recovery](../src/runtime/core/sessions/src/lib.rs#L65) chooses in-turn retries. [The engine](../src/runtime/core/engine/src/model.rs#L606) also decides whether a rejection blocks using HTTP status, then [computes another delay](../src/runtime/core/engine/src/turn/standing.rs#L96). [The app](../src/app/src/chats/drive.rs#L115) can end the same scheduled turn as failed after reading its recoverability flag. [The worker](../src/runtime/core/engine/src/worker.rs#L249) follows the scheduled deadline.
- [The existing regression test](../src/app/tests/unit/chats.rs#L912) demonstrates the divergence. An invalid request without a status ends the app run as failed but remains resumable. With HTTP 400 it blocks. The risk is inconsistent continuation across hosts, including after restart.
- Give session policy one typed decision for retry now, schedule later or block, with a delay where appropriate. Pass request purpose and normalized failure category. Keep provider-specific classification in adapters, persistence in the engine and presentation in the host. Test the same error through both hosts and summary compaction.

### 2. Claude-specific presentation owns real system operations

**Owner** — [shared tools](../ONTOLOGY.md#shared-tools) for execution. The harness owns model conventions.

- [Delegation](../src/definitions/harness/claude_code/delegation.rs#L36) calls a [profile-local Git runner](../src/definitions/harness/claude_code/worktree.rs#L10). That module builds checkout, status and removal commands. [File reading](../src/definitions/harness/claude_code/mod.rs#L207) calls a [profile-local PDF renderer](../src/definitions/harness/claude_code/pages.rs#L37) that creates files and runs an external process.
- Another profile would have to depend on Claude conventions or reproduce the execution logic. Extract typed Git and PDF operations with common permission, containment and effect handling. Leave Claude's worktree names, lifecycle messages, page-range syntax and result formatting in the profile. The review found no evidence of an authorization bypass.

### 3. Web tooling defines part of the model-facing contract

**Owner** — [harness](../ONTOLOGY.md#harness) for offered names, descriptions, schemas and result presentation.

- [The chat host](../src/app/src/chats/host.rs#L58) registers [web declarations alongside execution](../src/definitions/tools/web.rs#L33). The latter embeds model instructions such as citation policy as well as argument schemas. [The Claude profile](../src/definitions/harness/profiles/claude_profile.rs#L338) supplies its own native declarations and [calls shared search](../src/definitions/harness/claude_code/deferred.rs#L64).
- Keep the shared search backend and approvals. Move the common model-facing declarations into the shared harness profile and derive native variants there. Return structured results from operations where possible. Test both profiles against the same operation fixtures and their own wire fixtures.

## Boundaries that worked

- The [OpenAI adapter](../src/runtime/adapters/openai-responses/src/lib.rs#L322) translates statusless overloads into typed transient failures. The engine does not need the vendor's error string. The engine consumes the neutral replay projection. The [runtime facade](../src/runtime/core/src/lib.rs#L10) re-exports optional providers for composition.
- During this audit, concurrent work consolidated image reads and signature detection in [shared files](../src/definitions/tools/files.rs#L574). [Harness presentation](../src/definitions/harness/files.rs#L191) consumes the result. The duplicate observed in the earlier checkout is resolved.
- The [workflow extension](../src/app/definitions/workflows/software_factory.rs#L119) owns the factory baseline, evidence and verdict. [The engine](../src/runtime/core/engine/src/workflows/launch.rs#L73) admits opaque host data. Graph routing and feeds remain generic. The [viewer](../src/app/src/desktop/workflow.rs#L52) consumes workflow projections.
- FCA `ee6f2e9e` uses the runtime and Python bridge pinned to Syzygy `15480863`. Its `src/thesis_runtime/native/python/src/engine/workflows.rs` consumes phase inputs and implements launch validation. The new capture hook has a default. The review inspected FCA source only. Its pin remains unchanged. Downstream Rust code constructing a `PhaseInput` literal must supply the new field.

## Scorecard

| Dimension | /10 | Evidence |
| --- | ---: | --- |
| Interface clarity | 8 | Typed errors and workflow ports are clear. A scheduled result requires a second host interpretation. |
| Implementation readability | 7 | Long execution paths combine recovery, projection and lifecycle decisions. |
| Duplicate logic | 7 | Retry decisions and web declarations still have competing owners. Image operations are now shared. |
| Dependency inversion | 9 | Public ports, optional providers and generic graph extensions preserve host choice. Direct system operations in a profile remain a weakness. |
| Interface segregation | 8 | Scoped tool grants work. Some profile modules perform execution and presentation together. |
| Dead code | 9 | Traced active dispatch, registrations, optional features and an external consumer. No proven dead production path in this sample. |

The equal-weight mean is 48/6. Conformance is a separate requirement. File length alone did not determine any score.

## Size and scope

The inventory found **77 files over 500 lines**. Of these, 46 were production Rust files including inline tests, one was the native browser in C++, 21 were tests or trials, seven were fixtures and two were the README and lockfile. Of the 46 Rust files, 27 were in runtime, 11 in the app, five in reusable definitions and three in bindings.

Prioritize [model.rs](../src/runtime/core/engine/src/model.rs#L534) and [compaction.rs](../src/runtime/core/engine/src/compaction.rs#L774) when consolidating retry decisions. [read.rs](../src/runtime/core/engine/src/read.rs#L75) has 1,566 lines spanning typed events and status readers. [The workflow driver](../src/runtime/core/engine/src/workflows/driver.rs#L336) has 1,195 lines spanning scheduling, agent entry and completion. Those are review candidates. Preserve a single transition path if the modules are split. The other large files showed no reason for a size-only split in this sample.

## Verification and limits

The structural check covered 532 files, 63 path declarations, 24 workspace crates and 62 direct production dependencies. Negative probes rejected duplicate, stale and misplaced scopes, an unowned file, an unknown owner, a direct engine-to-provider dependency, a harness dependency on the app, a mandatory facade adapter and an unauthorized feature.

The all-feature run passed 695 tests with 19 ignored. Documentation targets passed in a separate run after concurrent builds replaced their dependencies. Formatting and workspace Clippy passed. The regression tests exercised rejection of incomplete ownership evidence, a 10/10 review that failed conformance, and recovery of an earlier ontology across an interrupted implementation. They also checked both native instruction envelopes.

The inventory above describes the audit at the time of review. The current CI check, `python scripts/check-architecture.py`, uses the ontology to validate direct production dependencies between workspace crates. File coverage and behavioral ownership remain review responsibilities.

The review sampled framework behavior and checked standalone provider callers. The factory tests use scripted models and isolated workspaces. They exercise actual launch, persistence, two harnesses and the decision gate without submitting work to live accounts.
