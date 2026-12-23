# Where evaluation time goes

[Overview](README.md) · [Engine branching](../branching.md) · [Runtime contract](runtime.md) · [FCA cutover](fca-cutover.md)

**Current implementation** · The observer consumes new events using a cursor per owned conversation. The CLI bounds concurrent cold workers. Each scheduled step writes a small progress event. The target produces a single final snapshot for grading, and usage and invocation journals stream to disk. The measurements below come from the original prototype. They are a baseline for further work, including supervised warm workers.

## What I measured

Local Windows runs at Syzygy `b98b690` and FCA `877ed575`. The model was scripted and tools were trivial. Times include the existing engine, Python host and evidence path. Temporary benchmark code ran outside the repositories. No production code changed.

### Repeated short cases

I used the `tiny` fixture and scripted provider in FCA's `tests/thesis_evals/test_cli.py`. Each trial creates a fresh target, performs one model request and one tool call, and grades the result. I alternated execution modes, discarded one warm-up per mode and measured ten trials per mode. The worker comparison starts after the CLI parent has loaded. It includes the process launch, request file and result read on the subprocess path.

| Execution path | Median | Observed range |
| --- | ---: | ---: |
| Normal CLI worker process per trial | 643 ms | 617–697 ms |
| Same worker function in a warm interpreter | 46 ms | 42–102 ms |
| Warm, with synchronous disk flushes suppressed for diagnosis | 30 ms | 29–32 ms |

Eight synchronous flushes accounted for a median 14.5 ms in the ordinary warm case. The in-process path lacks the CLI's hard watchdog. Suppressing flushes reduces durability. Neither shortcut alone is a production replacement.

### Longer conversations with the same durability

I used a second fixture with a scripted provider whose reply requests a single `advance` call. The tool increments state and terminates on the Nth reply. Each comparison used a fresh target, the real session adapter, a fresh directory and identical limits. I alternated which implementation ran first, discarded warm-up and used six paired repetitions per length. The timing spans programmatic `evaluate`, including final grading and evidence writes.

| Requests and tool calls | Current median | Incremental prototype | Reduction | Flushes in each |
| --- | ---: | ---: | ---: | ---: |
| 1 each | 47.8 ms | 46.9 ms | 2% | 7 |
| 8 each | 330.1 ms | 216.8 ms | 34% | 42 |
| 16 each | 964.4 ms | 461.1 ms | 52% | 82 |

At 16 requests the current path ranged from 909 to 1,029 ms and the prototype from 441 to 518 ms. Median time inside the recorder fell from 628 to 126 ms. Both paths had one usage report per request, two invocation rows per request, identical request and tool counts, and the same passing grade. I checked each completed invocation row against the full FCA projection of that run. I verified the count of start rows only. The single-conversation prototype did not exercise concurrent agents, real providers, crashes, retries or long external jobs.

**Interpretation.** Repeated projection dominates this particular long scripted case. These timings cannot establish the speed of a future Rust runner or a live model workflow. For live workloads also measure avoided model calls, provider queue time, first-token latency, tokens, tool execution and total billed cost.

## Why this happens and how to fix it

### 1. Rebuilding invocation history

FCA's `adapters/runtime.py:224–271` reads new events by position. For every request change it then calls `ChatService.invocations` in `src/thesis_runtime/conversations/_chat.py:1279`. That method projects a full transcript and looks up the preceding timestamp for each request. The underlying [engine transcript](../../src/runtime/core/engine/src/read.rs) reads the log from the beginning.

A separate instrumented 16-request run made 32 history calls and processed 272 rows. With one notification per start and end, this is twice the sum from 1 to N. Request bodies can grow with history as well.

The temporary prototype retained each start and its scope and original timestamp. It reused FCA's existing invocation projector for a start or matching end only. Everything else, including the full final snapshot, stayed on the existing path.

**Production design.** Consume committed [typed events](../../src/runtime/core/engine/src/read.rs). Use [Transcript::apply](../../src/runtime/core/engine/src/read/transcript.rs) where a full view is needed and a small request/usage projection elsewhere. Maintain a cursor for each conversation. Track the preceding timestamp as messages arrive. Key by trial, log/session, workspace, conversation and invocation. A repeated or out-of-order notification triggers a catch-up read. Never advance the durable evidence cursor past a failed write. Detect start/end gaps and drain existing child conversations before finalization.

### 2. Starting a process for every cell

FCA's `adapters/cli.py:111–167,256–275` starts a fresh process and waits inside the nested case, repeat and variant loops. Preserve a hard boundary around expensive, blocking and untrusted work.

- Start a bounded set of supervised workers. Lease a worker to one trial at a time. Reuse immutable fixtures, compiled descriptors and provider connection pools only within a matching authority and environment.
- Give every trial fresh engine state, conversation log, workspace, file store, subscriptions, callbacks, provider continuation state, RNG and judge context. Tear down subscriptions explicitly. Exit or recycle a worker on failed cleanup, deadline, resource leak or incompatible build.
- Keep a one-trial process or sandbox for executable candidates, untrusted tools and cases that cannot reset. The supervisor owns the wall clock, process-tree termination and partial receipt. Use process containment that also covers descendants on Windows.
- Bound independent concurrency by provider and tool budgets. Randomize or interleave arm order within blocks to limit drift. Preserve deterministic reporting order. Keep live admissions with ambiguous effects out of automatic retries.

### 3. Writing and retaining too much evidence

FCA's `core/evidence.py:70–84` serializes, opens, writes, flushes and syncs each journal record. `core/runner.py:121–144` snapshots after each scheduled action and again at completion and cleanup. `RuntimeSession.snapshot` can project the entire transcript and invocation list. This second cost depends on the number of scheduled actions, which was only one in the long scripted microbenchmark.

- Keep append handles open. Store large immutable bodies once per authorized study and reference them from events. Reserve full snapshots for requested boundaries and finalization. Preserve exact production request audits when present.
- In durable mode, acknowledge request and external-effect records before dispatch. Preserve usage and tool-start evidence on a killed worker. Keep a bounded supervisor-owned writer, backpressure and a final commit barrier. A notification callback that merely logs its own exception cannot guarantee durability.
- Allow buffered evidence for explicitly disposable, side-effect-free screens. Expose the last durable position and any loss on interruption. Never silently weaken a production audit requirement for speed.

### 4. Avoid unnecessary model work

Cache **immutable inputs** first. Reuse a retained baseline observation only when the study, sampling plan and candidate identity match. Mark it as reused. A new repeat needs fresh inference. Compare approaches at equivalent sample counts, including shared baselines in uncertainty estimates.

Use decision fixtures to reject obviously bad interventions cheaply. Before admitting a checkpoint for experimental replay, prove that the unchanged scripted target produces equivalent decisions after the cut. Invalidate a prefix when a changed prompt, tool schema, evidence source, provider continuation or policy would have affected it. Do not restore live external effects into a branch.

### 5. Share history without sharing execution

The [branching contract](../branching.md) lets the desktop and evals reuse the same immutable prefix. Separate the cost of sealing it once from the cost of publishing each fork. For a prefix of P bytes and N forks, aim to store P once plus N small references and the new entries each fork writes. Workspace and service snapshots have separate costs. Sharing history on disk does not guarantee provider cache hits or reduce billed input tokens.

For N comparable runs with a common prefix, the potential saving is approximately `(N − 1) × prefix cost − capture cost − N × restore cost`. Include context reconstruction, isolation, extra provider input and cleanup in restore cost. Compute this separately for billed cost and total compute time. Measure wall time directly under the intended concurrency. Independent full runs may overlap while every branch waits for the same checkpoint.

| Potential bottleneck | Test and response |
| --- | --- |
| Every fork reads or copies the source log | Fork 1, 10 and 100 times from a 10,000-entry chat. Measure bytes read and written, allocations and latency separately for capture, publish, first display and first request. Publishing a fork should only touch references and new state. |
| Deep forks replay the same ancestors | Measure a chain 100 forks deep, including a turn before and after compaction. Bound prefix resolution with cached ranges or a flattened immutable index. Verify exact order and retained files. |
| Scheduling scans unrelated branches | The current [agent listing](../../src/runtime/core/engine/src/agents/mod.rs) reads workspace creation records. Grow sibling count while holding the active owned tree fixed. Track rows visited by stop, resume, usage and sidebar refresh. Keep separate ownership and lineage lookups. |
| Linked descendants leak or durable snapshots depend on deleted files | Race fork publication with archive, cascading deletion and a crash. Check that all linked forks disappear and durable snapshots still restore. Repeat against memory and PostgreSQL. |
| The observer charges inherited calls again | Give source and siblings overlapping invocation IDs. Compare the receipt against a full projection of each new suffix and the one shared prefix. Check grader separation, wake isolation and terminal accounting. |

These are proposed benchmarks. The timings above measure the existing FCA evaluator and its incremental observer prototype. They do not measure checkpoint or fork performance.

## Correctness risks found in source

| Risk | Design response |
| --- | --- |
| [Invocation IDs are local positions](../../src/runtime/core/engine/src/entries.rs). FCA keys some recorder state by bare invocation or call ID. | Test interleaved conversations with identical IDs, repeated notifications and two roots for target and grader. Correlate tool calls within their originating request. |
| The [in-memory log](../../src/runtime/core/storage/src/log/memory.rs) scans a shared vector under a lock. | Use a separate log per trial first. Profile growing multi-agent histories before indexing. Any replacement must pass storage conformance, including conditional writes, joins, holds and watches. |
| FCA loads Python handlers and service factories from variant JSON in the parent. A variant can also set the validator in `suites/regressions.py:80`. | Resolve only trusted declarations. Validate an untrusted proposal as data before import. Lock graders, service oracles and executable paths to the study. |
| FCA snapshots can include `defect` and `held_out` in events and results. The verifier legitimately gets some case inputs. | Never give the proposer the raw output folder. A verifier's private sample inside one case is separate from a study's sealed test partition. Test both boundaries. |
| The CLI currently takes the first selected variant as baseline. `--seed` pairs fixture inputs only where a suite uses it. | Name the baseline in the plan. Preserve current defaults explicitly per factory. Report sampling noise, incomplete pairs and actual exposure. |
| JSON control files are read twice for planning and worker payloads. Callable source hashes alone omit captured fixture values. | Read once, validate once and seal the effective plan and assets. Have workers verify digests before admitting work. |

These risks are source findings. The snapshot exposure was also observed in a scripted implementation run. I found no evidence of an identifier collision corrupting a past comparison.

## Performance acceptance

Keep a reproducible benchmark beside the implementation. Measure release builds, warm and cold separately, at 1, 8, 16 and 64 requests. Add multi-agent fan-out, large tool results, a grading conversation, real Rust probes and a hard timeout. Record median and p95 latency with enough repetitions, peak memory, bytes written, flushes, event visits, throughput and orphan processes.

1. The incremental observer should process one start and one end per completed request. No full-history query on each update. Verify correctness against an independent full projection at the end.
2. Repeated short, trusted cases should avoid interpreter startup per cell. Alternate tenants and deliberately block a tool to verify clean reset, enforced deadline and accurate partial evidence.
3. Require evidence parity before adopting an optimization. Compare observer costs on the same machine under the same durability contract. Establish timing budgets on the machine that runs the benchmark.
4. Measure full-workflow cost separately. Retain a more complex execution strategy only when the saved time or inference cost justifies its operational burden.
5. For each replayable case compare full execution, capture plus one restore, and capture plus multiple restores. Record the break-even number of runs, including the cost of validating finalists in full. Report how often the screen would reject a full-run winner or accept a regression.

The focused baseline passed 79 Syzygy tests across callbacks, turns and workflows, and 171 FCA tests across `tests/thesis_evals` and `tests/thesis_runtime/test_delivery_architecture.py`. Those checks cover the current implementation. The proposed runner still needs its own parity, isolation and performance tests.

## Architecture review of the existing FCA evaluator

Scope is the 32 Python files in `src/thesis_evals`, with their Syzygy and FCA host interfaces traced at the revisions above. Six suite files exceed 500 lines. Prioritize the scheduling in `investigation_decisions.py` and the multi-stage lifecycle in `first_candidate.py` because their coupling affects migration. Keep the domain logic in `implementation.py`, `allocator_decisions.py`, `research.py` and `opportunity_closure.py` with its fixtures during the switch.

| Dimension | Score out of 10 | Basis |
| --- | ---: | --- |
| Interface clarity | 7 | Clear case and grade definitions. Ordering depends on a mutable deque. |
| Readability | 7 | Small generic runner. Control flow in the longest fixtures crosses several callbacks. |
| Duplicate logic | 6 | A judge runs its own step loop. The recorder rebuilds information the engine has already folded. |
| Dependency inversion | 8 | The generic core is independent of the application and works with a model-free target. |
| Interface segregation | 6 | A fixture can access provider, storage, budget, scheduling and bindings through one context. |
| Dead code | Unscored | No confirmed unreachable path in the reviewed flows. External experiment factories and imports limit static conclusions. |

The equal-weight mean of the five scored dimensions is **6.8/10**. This is a partial assessment of the current evaluator's interfaces. The proposed Syzygy implementation has no score until it exists.
