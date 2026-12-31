# Runtime evaluation contract

[Overview](README.md) · [Engine branching](../branching.md) · [Performance](performance.md) · [FCA cutover](fca-cutover.md)

**Implemented today** · The [shared Rust crate](../../src/runtime/core/evals/src/lib.rs) and [Python study API](../../src/bindings/python/evals/study.py) support trusted local trials, paired comparison and host-assisted replay. This design also sets out longer-term requirements for untrusted proposals, remote scheduling, controlled evidence access and automated selection. Those capabilities require separate hosts and are outside the current runner.

## 1. Make the trial the reusable unit

A **trial** executes one candidate on one case with one fixture seed and one repetition. A **study** fixes the conditions under which trials can be compared. A **batch** is a request for any subset of those trials. An optimizer can add candidates and request more work without starting a new study.

```python
study = evals.Study(experiment, directory, revision=revision, provider=provider, editable=slots)
base = study.baseline
edit = study.register(candidate, parent=base, hypothesis=hypothesis)
plan = study.plan(candidates=[base, edit], cases=screen, seed=7, repeat=2)
results = []
for result in study.run(plan):
    results.append(result)
    report_progress(result)

report = study.compare(results)
regressions = [p for p in report["paired"] if p["outcome"] == "regressed"]
```

`plan` validates the case and candidate controls offline. `run` streams receipts and reuses completed trial identities. `compare` operates on those receipts without provider access. `Study.run` admits both local callbacks and `ProcessExecutor` workers through an immutable Rust plan. The CLI uses the latter with bounded parallelism, process deadlines and ordered results. `study.export(results)` returns only per-case estimates on search cases. Keep the output directory private. Automatic trace diffs remain future work.

### Ownership and dependency direction

- `src/runtime/core/evals` is a workspace crate available through the [runtime facade](../../src/runtime/core/src/lib.rs). Keep the engine, storage and independent provider crates free of dependencies on evals.
- Separate the planner, trial lifecycle, evidence writer and comparison code from the engine adapter. A model-free case uses only the lifecycle. The adapter consumes typed engine events. Desktop forks use `Engine::checkpoint` and `Engine::fork_configured`. Isolated study replay uses `Engine::durable_checkpoint` and `Engine::restore`. Keep provider wire projection in the existing adapters.
- Expose the same contracts through [syzygy-python](../../src/bindings/python/README.md). Bind Python functions as opaque worker-local handles. Materialize JSON or bytes at persistence and process boundaries. A domain host supplies the runtime connection, credentials and tool registry.
- Keep process supervision and filesystem persistence behind executor and evidence interfaces. The default local supervisor can be embedded by a CLI or a workflow host. A new distributed scheduler is unnecessary for the first release.

| Concept | Minimum information or operation |
| --- | --- |
| Study specification | Suite, target and grader revisions, fixture identities, model and provider settings, common controls, permitted edits, splits, limits, reporting rules and baseline. |
| Case | Stable ID, family or incident, declared controls, setup, target factory, score function, environment requirements and optional replay support. |
| Candidate | Immutable source or configuration, dependency and build identity, requested edits. Parentage, rationale and predictions are separate lineage metadata. |
| Trial context | Seed, isolated workspace, bindings, shared counters and deadline, scheduled work, artifact writer and explicit target or grader scope. |
| Target | Start once, report completion, produce a final observation and close. A workflow target can expose named boundaries and host snapshot capabilities. |
| Grade | Nonempty named boolean checks, optional finite metrics, findings and evidence references. A grader error is distinct from an observed wrong answer. |
| Result | Identity, disposition, checks, metrics, measured use of edits, termination reason, faults, resource accounting and trace references. |

The minimum end-to-end example should run both a Rust coding-harness fixture with a scripted transport and a Python callable. The next example must run an actual FCA two-phase workflow.

### Keep the developer interface small

A case author implements `arrange(context)`, `build(context, fixture)` and `score(observation, fixture)`. A callable can use a default build adapter. A host with a running workflow supplies `start`, `finished`, `snapshot` and `close` through its target. The evaluator never reconstructs that workflow from its own copy of the phase rules.

For example, a verifier experiment can declare one editable prompt, check that the provider received it and still grade the program with the original oracle. A coding experiment can instead swap a versioned harness profile and run a fixed test command in a disposable workspace. Both return the same trial result. Neither needs to expose its fixture internals to the search algorithm.

### A checkpoint is a shared starting point

Use a **linked checkpoint** for a temporary branch in the same store. Source deletion also deletes linked branches. Use a **durable checkpoint** for independent trial namespaces, cross-worker restore and retained studies. Validate its digest and host assets before admission. Both lifetimes require an explicit restore scope.

```python
state = study.checkpoint(case.name, before="verification", seed=7)
trials = study.plan(cases=[case.name], candidates=["baseline", "review-v2"], seed=7)
comparison = study.compare(study.run(trials, checkpoint=state))
```

The [working example](README.md#running-a-paired-study) uses separate registration and planning. The experiment resolves a named boundary to a specific workflow run, phase, attempt and committed position. It can run the common prefix once or use an authorized retained checkpoint. Reject an ambiguous revisit. Capture **before** the phase resolves any editable input, including instructions, tools and seed data.

For each planned trial the adapter follows the [engine branching contract](../branching.md).

1. **Check eligibility.** Match the checkpoint version, case, fixture, seed, production definitions, prefix dependencies and required host snapshots. An edit is eligible only if it could first affect execution after the cut. Require a full run or an earlier cut when uncertain. Record a replan as a new execution mode. Never present a full run as a paired branch.
2. **Fork into a fresh trial namespace.** Restore the owned graph, workspace and services. Apply authorized edits to future decisions through the ordinary binding path. Both arms fork the same checkpoint, including the baseline. Neither runs in the source conversation. Keep provenance as an authorized reference with no route for messaging, cancellation or results back to the source.
3. **Run the normal target.** Drive the restored workflow through the engine and host. Disable unsolicited human input in unattended trials, including direct agent messages. Allow scripted answers only as declared fixture inputs through normal admission. Unexpected intervention makes the trial ineligible for automated comparison.
4. **Score and close.** Capture only new work as trial usage. Give the grader the necessary authorized observation, including historical evidence when specified. Release branch resources after durable publication. Keep the linked source alive through transient screens. Export a durable snapshot before releasing it for independent replay.

An evaluation workspace is separate from interactive chat discovery, subscriptions and workers. The study ledger owns trial lifetime. A fork has no execution owner in its source workspace. Candidate ancestry records which edit produced a version. Conversation ancestry records which state a run continued from. These can differ.

Keep three modes distinct in plans and reports. **Full** starts from the original fixture. **Decision fixture** starts from a domain-authored state with declared omissions. **Checkpoint** resumes measured execution at a validated boundary. A desktop chat fork using the current filesystem is insufficient for experimental restore.

## 2. Identity, execution and recovery

Freeze the effective study specification before admission. Hash canonical content, including relevant source and dependency revisions, fixture bytes, grader, model settings, tool schemas, resolved control implementations and environment image where applicable. Exclude secrets and display labels. An import path or a function name alone cannot identify code. Record any unpinned external dependencies explicitly and disable automatic reuse where equivalence is unknown.

A trial key includes study identity, partition, case and fixture revision, candidate digest, seed, replica index and execution mode. Include the checkpoint digest, cut and host snapshot identities for a branch. The allocated branch ID belongs in the receipt. Derive the fork request key from the durable trial claim so recovery rejoins the same branch. A fresh replica is a new sample even with the same seed. A comparison pairs by the same conditions **excluding** the candidate and uses an explicit baseline. Never count reading a stored result as a new sample. Give a no-change control a separate planned replicate set so identical code cannot produce a spurious perfect tie through deduplication.

1. **Plan.** Reject duplicate keys, absent cases, unauthorized changes and incompatible surfaces before provider calls. Skip intentionally out-of-scope cells explicitly. Persist the requested matrix and reserve applicable budgets.
2. **Admit.** Atomically claim the trial key before starting work. A duplicate joins a matching active or completed trial. Conflicting content fails. Keep a durable study ledger even when conversation logs are ephemeral.
3. **Execute.** Start the deadline before setup. Allocate a fresh environment. Arrange, build and start a fresh target or restore the approved checkpoint once. Drive ordinary engine turns or host callbacks. A target can also be a synchronous callable. An empty work queue while unfinished requires an explicit external wake source or an incomplete result.
4. **Observe and grade.** Freeze the target observation before grading. Give the grader separate state, bindings and trace scope. It can call a model under the same trial deadline and total budget. Preserve target and grader usage separately.
5. **Finalize.** Close on every cooperative exit, drain evidence, release resources and publish one immutable receipt atomically. Lost workers leave the supervisor responsible for process-tree cleanup and publication of a partial receipt. A receipt has one writer at a time, fenced by the active claim.
6. **Recover.** Resume from the study ledger. Reuse successful executions and explicit non-applicable receipts, dispatch unstarted work and reconcile ambiguous claims. An interrupted operation with possible external effects cannot be blindly repeated. Preserve the original receipt when scheduling an explicitly authorized replacement trial.

The local implementation uses exclusive trial leases, atomic publication and separate retry folders. Failed or incomplete attempts need a reconciliation note keyed by trial ID. On restart, inspect outstanding workers and any external effects before authorizing a retry. Keep this bookkeeping separate from production chat history and application job identity.

### Ordering and budgets

Run independent trials in parallel. Preserve the target's internal scheduling and production concurrency semantics. For host-driven fixtures expose `schedule(action)`, `schedule_next(action)`, `has_pending()` and a child scope with its own queue. The runner owns draining and step charging. Never hold a scheduler lock while invoking application code.

Use independent concurrency limits for providers, CPU-heavy tools and external jobs. Share budgets across descendant agents, retries, summaries, evaluation tools and graders. Track proposer spending separately at study level. Bound output at the provider and retain actual reported usage, including zero. Missing usage stays unknown. Estimating dollars requires a recorded pricing policy and enough usage detail.

Charge the common prefix and checkpoint creation once to the study. Record restore time, fresh inference, tools and grading per trial. Report both marginal cost after the cut and total study cost. Restore the same task budget remaining at the cut for each arm. A fork cannot reset the benchmark's limits. Count tokens actually billed on a rebuilt request even when the earlier messages are shared in storage.

[Host::reserve_request](../../src/runtime/core/engine/src/host.rs) runs **before** [the claim](../../src/runtime/core/engine/src/turn/journal.rs). Distinguish reservations from admitted requests. A failed claim can retry without double charging. Use per-conversation reservations and reconcile against committed starts. Count evidence ranking separately when the [ranker path](../../src/runtime/core/engine/src/compaction.rs) bypasses that reservation. An external ranker needs its own pre-call limit. Report rejected calls separately from actual tool dispatches.

Hard timeouts require a killable worker. In-process execution only promises cooperative cancellation. Remote jobs may outlive a terminated process. Preserve their submission references and reconcile them before deciding whether further execution is safe.

## 3. Editing the harness safely

A domain advertises typed, versioned edit points such as prompt slots, seed builders, tool descriptions, evidence selectors or recovery policies. Match against trusted workflow, phase and role metadata. Resolve fixed controls first. A permitted candidate can replace a matching editable binding. Unknown or ambiguous matches fail.

| Authority | Allowed changes |
| --- | --- |
| Study owner | Fixtures, graders, providers, test partitions, budgets, trusted service doubles and execution policy. |
| Proposer | Only the declared editable surface. Begin with data and registered component choices. |
| Evaluated target | Ordinary tools and information available at that production decision. |
| Grader | Frozen target observation and private grading inputs. No candidate overrides in its environment. |

Record whether an edit was selected, rendered or actually executed, with an event reference. Define the required level per edit. A changed prompt appearing in a request is stronger evidence than resolving its slot. Tool substitution still passes the advertised schema and production policy. A service override capable of manufacturing success belongs to the study owner.

Executable candidates require a separate build and execution boundary with constrained files, network, credentials and resources. The supervisor validates data before resolving imports. Mount only the authorized candidate and fixture inputs. A worktree, a restricted working directory or a subprocess alone cannot enforce those rules. Delay arbitrary generated code until this boundary exists.

## 4. Evidence and comparison

Consume committed facts incrementally per log, workspace and conversation. Maintain a high-water position, start/end index and tool correlations. Wake notifications are hints. Read through the committed position again at finalization. Store a provider audit once and reference it from later events. Preserve unavailable audits as unavailable. Never synthesize provider-native messages.

Subscribe to each trial's `execution_tree` and the separately registered grader scope. Initialize cursors at the restored positions. Treat inherited events as read-only context with source-qualified references. Never ingest them as new requests or follow fork links into another trial. Compare matching post-cut decisions and show the first observed divergence. Multiple suffixes from one sampled prefix measure conditional variability. Group them by checkpoint when reporting uncertainty.

| Reader | View |
| --- | --- |
| Operator and trusted grader | Private canonical record, manifests, raw provider audits when available, fixture state, receipts and grading evidence. |
| Proposer during search | Search cases only. Candidate source, checks, approved trace fields, observable model/tool exchanges, edit use and resource metrics. |
| Validation selector | Predeclared aggregates and protection checks under a bounded selection budget. |
| Final assessor | Sealed cases, after nomination. Keep test traces and scores outside further optimization. |

Create a separate allowlisted search export. Filter nested tool payloads, snapshot contents, wire bodies, attachments and paths. Exclude judge conversations, grader prompts, secrets, private labels, future receipts and sealed partitions. Test with canaries across every export and query path. Preserve useful detail from successful and failed trajectories. A private archive can remain complete even when only a subset is visible.

### How to count a trial

Keep execution status, behavioral grade and edit exposure independent. A successful execution can produce a failing grade. A correct answer can leave an edit untested.

| Observation | Workload report | Evidence about the edit |
| --- | --- | --- |
| Both arms finish and exercise the intended behavior | Count both grades | Compare checks and costs. |
| A verifier change never reaches verification | Keep the end-to-end result and record the missed phase | No claim that the verifier edit worked. |
| Candidate exceeds a declared task limit | Record an unsuccessful attempt and the consumed resources | Report the timeout separately. |
| Worker fails, provider is unavailable or external outcome is unknown | Show the affected planned cells and missing coverage | Block a verdict that depends on the missing data. Reconcile before any replacement. |
| Declared case selector excludes this arm | Show as inapplicable outside the eligible population | No inference or scoring. |

Freeze the eligible workload before observing results. Show both all planned outcomes and the narrower set of comparable pairs. Report the existing FCA `passed` rule separately where a required unused override precludes a passing comparison. A candidate cannot shrink its denominator by failing early.

Return case-level recoveries, regressions, unchanged successes and unchanged failures, with separate cost deltas. Show repeated outcomes by incident or task family. Repetitions measure variability on one input. They do not create new independent incidents. For small samples report counts and ranges. Reserve stronger claims for sufficiently many independent groups. Compare repeated search procedures under the same total evaluation and inference budgets.

## 5. Search, branching and promotion (future workflow)

Use a host-registered [workflow definition](../../src/runtime/core/engine/src/workflows/definitions.rs) for the optimizer. Keep search policy out of the runner.

```text
Measure baseline → Propose → Validate → Request batch → Compare → Decide
                      ↑         │            ↑                     │
                      └─ repair ┘            └── more samples ─────┤
                      └────────────── next proposal ───────────────┤
                                              freeze or stop ◀────┘
```

Use a fresh agent phase for proposals. Use host code for plan validation, comparison and budget checks. For slow batches, submit work to the evaluation supervisor and return its durable reference. Let the host deliver the completion through the existing engine mechanism. Keep worker slots free while waiting. A resumed workflow joins by identity. A losing score is a successful evaluation operation.

The decision can request extra trials for an existing candidate, return to proposal, stop for exhausted budget, or nominate no winner. Invalid proposals consume proposal budget. Only promote a finalist for review if it meets predeclared correctness and cost criteria, preserves protected behavior and has sufficient coverage. Keep the incumbent when the evidence is inconclusive.

Start with five proposals as an illustrative pilot, a fixed model, a measured baseline, paired fixtures and protected successes. Give each fresh proposer the searchable archive, including failures. Require a hypothesis and predicted changes. Compare likely improvements and costs, then freeze one candidate before sealed assessment. Publish a report and reviewable diff. Deployment is a separate action.

Add optimizations in increasing order of risk.

1. **Adaptive allocation.** Screen on a balanced subset and extend near ties. Periodically sample rejected candidates to detect screening bias. Reserve a fixed independent final evaluation. Keep the same API for a fixed grid or an adaptive sequence.
2. **Component attribution.** Keep compatible implementations per slot. Compare parent, edit A, edit B and A+B on the same cases to reveal interactions. Learn which combinations deserve trials only after collecting enough observations.
3. **Decision replay.** Use a decision fixture or validated engine checkpoint for cheap screens. Periodically compare screening decisions with full runs, including rejected edits. Track missed recoveries and regressions by incident. Disable a screen that systematically misranks candidates.
4. **Validate in full.** A saved transcript supports inspection. Reusing a recorded reply after changing its input does not measure model behavior. Re-execute from the earliest affected decision, and rerun finalists from the beginning on independent cases. Report branch results separately from full trials.
