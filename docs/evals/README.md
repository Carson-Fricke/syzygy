# Evaluating and improving harnesses in Syzygy

**Runtime design and implementation guide**

Make evaluation a runtime capability. A developer, a CI job and an autonomous optimizer should all be able to ask the same question and get the same evidence.

> If we change this part of the harness, which behaviors improve, which regress, and what does it cost?

## One engine, two ways to branch

In the desktop, fork a chat or a subagent at a chosen turn. The new chat appears beneath its source and runs independently. For an evaluation, fork a workflow at a known decision, try two harnesses and measure what changes. Both use the same [engine checkpoints and forks](../branching.md).

```text
                        CI, FCA thesis_evals, search workflow
                                        │
       Desktop                    runtime::evals
   chat, steer, fork         plan, run, observe, compare
             │                          │
             └─────────────┬────────────┘
                     runtime::engine
              agents, workflows, branching
                    /              \
          runtime storage        host capabilities
          log, shared history    tools, workspace, services
```

**Ancestry, ownership and interactivity are separate.** A fork keeps its direct parent. A subagent can accept user messages while it works for its owner. Stop and accounting follow ownership. The sidebar, archive and deletion follow ancestry. Linked forks are cheap and disappear with their source. Durable checkpoints independently retain state for later studies.

## Who does what

| Owner | Decides |
| --- | --- |
| Syzygy engine and storage | How to capture a position, preserve shared history, create an independent branch and run agents and workflows. |
| Syzygy evals | How to plan, isolate, meter, observe, repeat and compare trials. How to check if a checkpoint is valid for a comparison. |
| Application or benchmark | What a representative case looks like, what may change and what counts as success. |
| Optimizer | Which changes to propose, which trials to run next and which evidence justifies recommending a candidate. |
| Operator or release process | Which recommendation to adopt. Evaluation never changes the active harness. |

`syzygy-runtime-evals` sits beside the engine. Its Rust `Study` admits a plan, checks coverage, locks trials, and reopens matching receipts. It also supplies budgets, process supervision, durable evidence, proposal validation and comparison. The optional Python binding hosts Python factories, meters committed events and translates callback results into receipts. FCA supplies declarations, production targets and domain scoring.

## Running a paired study

FCA exposes Syzygy's Python contracts from `thesis_evals`. Supply a trusted `provider(variant, limits)` factory and a revision covering the model, host, fixtures and grader. The first arm is the baseline.

```python
from thesis_evals import Experiment, PromptOverride, Proposal, Study
from thesis_evals.suites.implementation import cases

case = next(c for c in cases() if c.name == "implement-study-sound")
study = Study(Experiment("review", (case,)), output, revision=revision, provider=provider,
    editable=("implementation.verify.instructions",))
state = study.checkpoint(case.name, before="verification", seed=7)
edit = PromptOverride("implementation.verify.instructions", revised_instructions)
study.register(Proposal("review-v2", (edit,)),
               parent="baseline", hypothesis="Require an independent numerical check")
batch = study.plan(seed=7)
screen = study.compare(study.run(batch, checkpoint=state))
full = study.compare(study.run(batch))
```

The checkpoint records the shared prefix once, before the engine enters verification. The implementation must settle its jobs first. Changes to the model, tools, services or earlier prompts require full runs. Each replica restores into its own private workspace and pays the same prefix against its limits. A replay only measures the new work. With two scripted arms this takes nine provider calls, compared with twelve for two full runs.

## Reading and resuming a study

Use `study.plan(seed=7, repeat=3)` for three samples on one fixture. The report retains individual pairs, averages replicas within cases, then weights cases equally within each incident. A missing arm or mismatched identity is an error. An incomplete or unexercised pair withholds the corresponding estimate. These estimates describe the sample and are not a significance test.

A `plan-<id>.json` file precedes dispatch. Existing successful trials reuse their retained evidence, even when a later plan adds an arm. An active lease refuses a second writer. For a failed or interrupted trial, inspect the original folder and external effects, then pass `reconcile={trial_key: reason}` to `run`. Each retry has a separate directory. Pin external services explicitly using `provider_revision` for opaque handles, and declare fixture files through `dependencies`. Changing a dependency requires a fresh study.

Only a trusted host loads variant files and code. `Proposal` accepts prompt replacements at declared slots. Give a proposer only `study.export(rows)`, never the study directory. Export omits held-out cases, raw observations and grader findings. Keep the final confirmation set separate from search. A process watchdog enforces deadlines for `ProcessExecutor` trials. In-process callbacks and prefix capture require cooperative cancellation.

## The first evaluation milestone

Ship **one trustworthy comparison**. Supply two harness versions and a small set of cases. Get a report that answers four questions.

- Which cases recovered, regressed, stayed the same or failed to finish?
- Did the edited component actually run, and what changed in the model's input or tool behavior?
- How much extra time, inference and tool work did each arm use?
- Can a reviewer inspect the relevant evidence and repeat the comparison from the recorded configuration?

Prove this with a scripted Rust agent and a Python callable. Deliberately introduce one regression, one unused edit and one timeout. The report must distinguish all three. A table of scores alone cannot show whether an intervention worked.

## The first useful experiment

FCA's implementation agents are instructed to fetch the brief at startup. The phase already has it. Can including a short brief in the initial context save a request without compromising independent verification?

1. **Measure the current harness.** On the eight implementation cases, establish how often agents actually fetch the brief, miss evidence or change already-correct code. If those costs are negligible, pick another intervention.
2. **Prove the runner first.** Compare the baseline with a verifier instruction change using the existing `implementation.verify.instructions` slot. Show which requests saw it. Keep a no-change control.
3. **Test the procedural change.** Add an FCA-owned seed option that supplies the entire brief when it fits and keeps the existing read path otherwise. Make the instruction conditional on what was supplied. Keep source reads, handoffs, evidence requirements and grading fixed. Compare instruction alone, seed alone and both together if attribution is unclear.
4. **Decide from the evidence.** Report verified outcomes, wrong repairs, missed defects, unnecessary edits, time, requests and tokens by case. Protect sound programs. Count the cost of input added up front. Validate a frozen finalist on independent cases before making a deployment claim.

The eight cases can demonstrate that a change reached the intended role and had a measurable effect. Generalization requires new cases.

## How the system improves a harness

A search workflow starts with a measured baseline. A proposer inspects authorized traces and submits an immutable candidate with its parent, hypothesis, expected behavior changes and successes to protect. The runner validates it and returns per-case evidence. The optimizer can ask for another sample, a different case, an ablation or a new proposal.

Keep every attempt, including discarded candidates. Show the earliest observable divergence in paired traces, the exact component used and the downstream outcome. Evidence of a divergence suggests a hypothesis. A controlled comparison tests it.

Start with a simple fixed-budget search. Once it works, try selecting informative case and candidate pairs, recombining compatible components, and replaying decisions from a shared prefix. Compare each search method against the simple loop at equal total cost, using independent search runs and unseen tasks. The runtime API stays the same.

## Delivery and further work

The [engine and desktop](../branching.md), shared runner, FCA migration and first implementation-workflow replay are in place. The table below also describes broader acceptance goals. An autonomous proposer, sealed search archive, distributed workers and automatic promotion are outside the current implementation.

| Work | Deliverable | Evidence to move on |
| --- | --- | --- |
| Engine and desktop 1 | Typed parents, separate traversals, capability-driven controls and interactive delegates | Direct steering reaches exactly one agent. Existing logs load. A fork fixture is excluded from the source's execution, budget and cancellation. |
| Engine and desktop 2 | Shared history, conversation checkpoints, chat and agent forks, archive and deletion | Fork at a turn, reopen, continue independently and delete either side. Pass retention and crash tests on both stores. |
| Evals 1 | Full trials, native observer, minimal Python binding, supervised execution and reports | A Rust harness and a model-free target use the same API. A scripted comparison accounts for every request and shows the changed input. |
| Evals 2 | FCA cutover with the existing CLI and declarations | Production agents and workflows preserve case semantics, evidence, timeouts, judge isolation and job recovery. |
| Shared replay | Host snapshots, isolated workflow restore and paired trials from a checkpoint | The unmodified branch reproduces a scripted full run after the cut. An edit reaches only the intended phase. Unsupported restores fail before dispatch. |
| Optimization | Search workflow over the same eval API | An unattended run can propose, compare, reject, resume and nominate a candidate within a fixed budget using full trials or validated replay. |

**Optimize evidence collection first.** In a local 16-call scripted trial, processing just the new events reduced median elapsed time from 964 to 461 ms while retaining all 82 disk flushes. A separate one-call benchmark showed that repeated process startup dominates tiny cases. Live inference needs its own measurements.

## Detailed design

- [Checkpoints, forks and interactive agents](../branching.md) covers the engine contract, desktop behavior, storage and deletion.
- [Runtime and optimizer contract](runtime.md) covers the evaluation API, execution semantics, replay, isolation and selection.
- [Performance and failure analysis](performance.md) covers measured bottlenecks, the prototype, risks and acceptance tests.
- [FCA cutover](fca-cutover.md) maps owners, source files, tests, rollout and rollback.
