# FCA cutover to Syzygy evaluations

[Overview](README.md) · [Engine branching](../branching.md) · [Runtime contract](runtime.md) · [Performance](performance.md)

## End state

FCA keeps `python -m thesis_evals`, its public experiment declarations, domain adapters, fixtures and scorers. Syzygy supplies the runner, execution controls, observation and comparison through the existing native extension. Production Thesis and its runtime continue to have no Python dependency on `thesis_evals`.

**Keep the declarations thin.** An FCA factory still returns an `Experiment` describing named cases, controls and variants. Use the shared Syzygy declaration types behind the existing imports. Bind a declaration to a study, case and seed to obtain a runnable experiment. Keep live handles, counters, checkpoint storage and execution policy out of the declaration. This preserves existing suite authors' code and gives Syzygy one implementation of planning and execution.

For agent and workflow cases, FCA arranges the domain state and launches the actual Thesis target. Syzygy runs its configured agents, tool calls, delegations, phase transitions, revisits and jobs. Grade the resulting domain artifacts. Keep a genuinely model-free case a callable. The optimizer is a separate workflow that can request these experiments.

The inventory and migration checklist below describe the starting point (FCA `877ed575`, Syzygy `b98b690`). The current revision lives in FCA's `src/thesis_runtime/native/python/Cargo.toml`. The local `thesis_evals/core` package has been removed. Both front ends use the pinned binding. `tests/thesis_evals/test_checkpoints.py` exercises the first verification boundary, reopens the saved cut and compares replay against a full run. Other suites use full runs unless their case supplies a validated capture adapter.

### Inventory from the executable factories

| Factory in `src/thesis_evals/suites/__init__.py` | Cases | What to protect |
| --- | ---: | --- |
| `regression_experiment` | 10 | Knowledge retrieval, execution decisions, SDK validation and interruption. |
| `implementation_experiment` | 8 | Two production roles, direct verification entry, checked source and behavior, correct code left alone. |
| `research_experiment` | 17 | Production investigation, probes, accepted reviews, attribution and decision order. |
| `allocator_decision_experiment` | 8 | Counterfactual pairs, cited evidence, blind assessments and time to commission. |
| `msft_discovery_regression_experiment` | 13 | Exact historical decision boundary, relevant receipts and original failure rejected by the same grader. |
| `first_candidate_experiment` | 3 | Durable external job identity, frozen code and one sealed replay per construction. |

There are 59 memberships and **50 distinct case names**. Eight names occur in multiple factories. The README's seven factories and 55 cases predate removal of the equity-brief factory. Generate the inventory at test time. Preserve factory-specific controls when executing a shared case. Count a shared incident once when assessing independence.

Group related incidents, slight variations and control pairs before splitting. The three first-candidate cases measure economics, and two overlap in development dates. Keep them outside routine optimization. Passing eight implementation cases is useful regression evidence. A credible selection test needs independent problems, including new sound programs and new defects.

## Ownership by file

| Current FCA source | Destination and action |
| --- | --- |
| `src/thesis_evals/core/contracts.py` | Move generic definitions and validation to Syzygy. Preserve Python construction, callable fields and uses of `dataclasses.replace` through one shared declaration layer. |
| `core/bindings.py` | Move merging, selectors, validation, edit identity and use counts. FCA resolves actual prompt slots, tools and services. |
| `core/runner.py` | Replace local loops and counters with the Syzygy trial lifecycle. Keep domain setup, target completion criteria and scoring in suites. |
| `core/evidence.py` | Move manifest, artifact, digest, observation and usage accounting. Update direct imports in `msft_incident.py`, `implementation_incident.py`, `opportunity_commission.py` and `first_candidate.py`. |
| `adapters/runtime.py` | Keep `ChatService`, `Conversations`, registry and trusted scope mapping. Replace tree scans, audit rebuilding and local counters with a native trial observer and budget. |
| `src/thesis_runtime/native/python/src/engine.rs`, `engine/host.rs`, `log_store.rs` | Bind typed parent views, execution traversal, capabilities and checkpoint operations. Preserve legacy owned-parent fields for existing callers and reserved creation metadata across storage adapters. |
| `src/thesis_runtime/conversations/` | In `_chat.py` and `_conversations.py`, use execution membership for messages, usage and scheduling. Audit `_agents.py` and `_feeds.py` for owner and phase routing. |
| `adapters/agent.py`, `adapters/callable.py` | Keep FCA-specific agent setup. Use shared lifecycle and callable support. |
| `adapters/cli.py`, `__main__.py`, `__init__.py` | Keep the user-facing commands, suite lookup, provider factory and public exports. Delegate planning, supervision, evidence and reports. |
| `adapters/probe.py`, `strategy_replay.py`, `market_replay.py` | Stay in FCA. Rust compilation, SDK execution, harness admission and market receipts are domain behavior. |
| `suites/`, `fixtures/` | Stay in FCA. Preserve inputs, live difficulty, negative controls, grades, timing and provenance. |

## Integration details that affect correctness

**One native extension.** Add an opt-in eval registration to [syzygy-python](../../src/bindings/python/src/lib.rs). Update both Git revisions in `src/thesis_runtime/native/python/Cargo.toml` together and regenerate the native lockfile. Register the API in `src/thesis_runtime/native/python/src/lib.rs` under the existing `thesis_runtime._native` identity. Keep the FCA engine wrapper in FCA. Have it attach the shared observer to the trial's log and pass scoped host callbacks. Avoid a second extension with competing copies of engine types. Release the Python interpreter lock during native waits and reacquire it only for Python callbacks. Keep Python objects and callback queues local to their worker.

**One delivery path.** Preserve `Conversations`, canonical incoming delivery, the provider projection, trusted policy and the engine's tool-result writer. Tests must exercise actual requests and accepted results. The observer only reads. The target's provider audit is the source of truth, even when a provider supplies no audit. A delivery or evidence failure before dispatch must prevent the external call when durability is required.

**Scope by execution.** Expose the engine's structural tree separately from `execution_tree`. Existing `tree` calls in `_chat.py` (history and invocation views), `_conversations.py` (wake detection) and `thesis_evals/adapters/runtime.py` (evidence) must follow ownership or move to the scoped observer. Restore each trial with its own root, chat metadata and remapped workflow and agent references. A source ID may appear in provenance only. A hidden UI row is insufficient isolation.

**Keep Thesis input rules.** The new interactive delegate default belongs to the app. Retain production phase ownership, explicit completion, return routing, one-shot policies and the host's input restrictions in FCA. Admit only declared fixture input during unattended trials. Reject stale attempts and keep the grader outside the target's ownership tree.

**Separate experiment controls from proposed edits.** Keep `--variant-file` available to the trusted experiment owner. The optimizer submits a narrower object. It can replace the verifier instructions, for example, but cannot choose a different model, an easier case, a Python import, a judge, `implementation.execution` or `settings.validator`. Apply a registered tool response override after schema and policy validation. Keep the original operation metadata and trusted phase scope.

**Make pairing explicit.** Resolve the existing CLI's first selected arm as the baseline during plan creation and persist that choice. The implementation suite uses `baseline`. The default first-candidate comparison uses `before-construction-changes` against `current`. With a single arm, report absolute results. A declared case selector may skip a trial. An applicable override that never ran cannot count as a passing FCA comparison. Preserve statuses, per-check outcomes, `variant_applicable`, `variant_exercised`, paired deltas and missing-pair reasons in the report.

**Order is part of the fixture.** Replace the following uses of private queue state with explicit runner operations.

| Existing caller | Required behavior |
| --- | --- |
| `suites/allocation.py:78–124` | Run the judge in a fresh child scope with its own queue, fixed instructions, separate transcript and no candidate controls. Charge it to the same deadline and resource totals. |
| `suites/investigation_decisions.py:672` | Use `schedule_next` to run the recorded decision before ordinary boot turns. Assert the actual message and action order. |
| `suites/first_candidate.py:404–433` | Check for other pending work before rescheduling the transition from commission to implementation. An empty queue must not spin. |
| `adapters/runtime.py:336–365` | End only at the existing target predicate or a valid final assistant reply with no pending work. Preserve interrupted and terminal tool behavior. |

**Protect external effects.** In `market_replay.py` and `first_candidate.py`, retain the application submission and its one `job_id` before dispatch. Keep the retained submission store in durable trial storage. Never replace it with a trial ID. Acknowledgement mismatches are protocol failures. After an ambiguous submission, reconcile the retained ID and accepted input digest. Preserve the freeze before the sealed replay and the absence of a later model turn. Use recorded or simulated receipts for migration tests. Never double-submit a live job to compare runners.

## First checkpoint experiment

Use a scripted `program-implementation` case that actually routes from `implement` to `verify`. Keep the existing direct-entry `verify` fixtures for regression coverage. They test a prepared decision and cannot establish that a live workflow restored correctly.

```python
# Proposed interface on the bound experiment.
state = experiment.checkpoint(before="verification")
baseline = evaluate(state, harness=current)
candidate = evaluate(state, harness=modified)
comparison = compare(baseline, candidate)
```

1. Map the public boundary `verification` to the next `verify` attempt. Pin the run, attempt and accepted handoff after implementation commits its program and before verifier configuration or seed construction. If that boundary cannot be isolated, choose an earlier valid cut explicitly.
2. Capture a durable engine checkpoint and FCA host state together. Linked checkpoints only support temporary comparisons within the source lifetime. Include the brief, mandate, exact program revision and files, transition ledger, fixture clock, service state and pending phase preparation. Keep hidden tests and grader controls private. Restore into fresh trial stores. Resume the actual pending phase once, without relaunching the workflow.
3. First compare an unchanged restore with a full scripted run. Check the verifier request, phase ordering, evidence, tool policy, grading and any route back to `implement`. Normalize only fresh identities and incidental timing. A missing dependency disables replay for that case.
4. Fork twice from the same checkpoint. Change only `implementation.verify.instructions` in the candidate. Confirm the edit reached the verifier, the source stayed untouched and neither branch received the other's events. An implementation seed change needs an earlier checkpoint or a full run.
5. Report conditional results and marginal cost alongside the shared prefix cost. Validate promising changes on full held-out cases. Keep cases with live, irreversible submissions on the full path unless the host supplies a safe simulation.

## Cutover sequence

### A. Freeze observable behavior

Run the current scripted suite. Capture representative normalized receipts for a callable, ordinary agent, retry, tool refusal, child workflow, semantic judge, timing-sensitive incident, timeout and frozen construction. Include both a pass and an intentional failure. Record source revision and fixture digest. Normalize incidental test IDs and wall-clock measurements while preserving correlations, order and measured-field presence.

Retain the current offline listing, explicit `--case` or `--all` selection, `--run`, provider selection, repeat and seed pairing, fresh output directories, hard deadline and explicit limits. The existing CLI's exit 1 can mean a completed negative comparison. A machine caller reads the structured receipt. It must distinguish wrong behavior from worker failure.

### B. Deliver the shared runner in Syzygy

Test lifecycle, storage conformance, scope validation, ordering, timeout supervision, usage accounting, incomplete results, paired reporting and recovery in Syzygy. Include a direct Rust example and a Python host fixture. Bind one matching revision of both crates in a migration branch. Prove import, offline discovery and a model-free trial before porting suite code.

### C. Prove the replacement in FCA

Use a test-only comparison against the captured receipts. Port ordinary agents and implementation first, then investigations, allocator and incident cases, finally first-candidate with a simulated harness. Compare normalized observations, tool schema and policy enforcement, actual overrides, judgments, evidence hashes and accounting. Preserve regression checks that reject the original bad action. Diagnose changes in semantics individually. Do not loosen a grader to achieve parity.

### D. Switch all public entry points together

Switch CLI and programmatic evaluation in the same FCA change. Delete superseded runner, bindings and evidence logic and remove direct imports of the old core. Keep one active contract. Update `tests/thesis_evals/test_boundaries.py` in that change because it currently requires all four core files. Require the new implementation and forbid production imports of `thesis_evals`, reverse domain dependencies in Syzygy, duplicate runners and optional test bypasses.

Update `src/thesis_evals/README.md`, adapter and suite documentation, `.github/architecture/repository.md` and `.github/architecture/thesis-agent-workflow-runtime.md`. Confirm `tests/thesis_runtime/native_sources.py` resolves the two dependencies to the same locked source. Preserve the CLI files consumed by active tests and analysis, or update the producers and consumers together.

### E. Enable replay per case

Full-run parity is sufficient for the runner cutover. Enable checkpoint trials only for cases that pass the unchanged-restore comparison and isolation checks above. Record their supported boundaries and snapshot versions. A failed replay check leaves full trials available. Never silently change the mode of a planned pair.

### F. Release and rollback

Start with a bounded trusted run in an isolated environment. Compare coverage and evidence integrity before enabling autonomous proposals. Keep hard deadlines on by default. Upgrade performance modes independently after their equivalence tests pass.

Rollback is deployment of the prior FCA build and its pinned dependencies as a unit. Stop new admission, drain or quarantine outstanding trials, reconcile external jobs under their retained identities and keep evidence under its original study. Start a fresh study after rollback. Never reinterpret incompatible receipts, restart ambiguous work or maintain two permanent runner implementations.

## Release checklist

- Offline enumeration matches the six factories and 50 distinct cases at the reviewed revision. Shared cases retain their original factory semantics. Unknown controls fail before provider calls. Out-of-scope cells consume no inference.
- Existing evidence locations remain available to authorized readers, including `manifest.json`, `events.jsonl`, `invocations.jsonl`, reported `model_usage.jsonl`, `result.json` or `termination.json`, and paired `summary.json`. Timeouts retain partial evidence.
- A rejected tool, a retry, two conversations reusing the same invocation number, and a judge all produce the right independent counts. Missing usage and reported zero remain distinct.
- Scripted normal, failure and interruption paths pass, including `tests/thesis_evals`, `tests/thesis_runtime/test_delivery_architecture.py`, provider projection and job admission/reconciliation tests. Run the full prescribed integration checks once edits freeze.
- The search export contains no private fixture, judge or sealed-test canaries. Reusing a warm worker leaves no prior conversation, callback, credential, workspace or pending job visible.
- A fork with a running agent cannot change the source's wake set, accounting or return messages. Deletion cascades to linked forks. A durable study survives source deletion. A checkpoint branch cannot submit a captured job again. Retrying its trial claim rejoins the same branch.
- Selection reports include an explicit baseline, denominators, coverage, incomplete trials and paired outcomes. No release claim rests solely on a search-set improvement.
