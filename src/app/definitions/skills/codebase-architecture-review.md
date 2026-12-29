---
name: codebase-architecture-review
description: Audit architectural ownership and score a repository, subsystem or changed scope against the seven-dimension architecture rubric. Use for architecture assessments, ontology conformance and software factory architecture reviews. A routine change review alone does not call for this assessment.
---

# Codebase architecture review

## Original criteria

> Please read through the codebase and identify how clean, readable and strong it is. Any files over 500 lines are suspect. Any dead code is suspect. A 9/10 codebase has clear interfaces, highly readable implementations, no duplicate logic, dependency inversion and interface segregation adhered to throughout.

## Establish ownership before scoring

Identify the scope and revision reviewed, including relevant local changes. Trace representative behavior from real callers through interfaces to implementations. Check what other applications consume before concluding code is unused. For Syzygy, include FCA when available and account for providers that can be used independently.

Read each affected repository's root `ONTOLOGY.md`. Resolve the most specific matching folder or file, inheriting parent constraints. Separate the ownership tree from permitted dependencies. A dependency permits using another component's contract. It does not transfer its decisions. Where a repository has no map, label the boundaries as inferred and justify them from instructions, contracts, callers and tests. Flag an inaccessible or contradictory map as insufficient evidence.

For each changed responsibility, or each sampled responsibility in a broad audit, identify its canonical owner, implementation, consumers and prohibited dependencies. Trace alternate implementations and deleted paths. Look for decisions taken in the wrong place even when the dependency graph compiles. A vendor name in a fixture, comment or re-export alone proves no violation.

Independently compare the plan with the actual change. Compare any added, changed or deleted ontology with the pre-edit version and the request. A proposed rule cannot justify its own violation. Accept a requested boundary change only when the affected contracts and consumers have migrated. Distinguish pre-existing issues from regressions and unfinished requested work.

Report **conformance** separately as pass, fail or insufficient evidence, with paths and concrete evidence. A misplaced responsibility, competing owner, forbidden dependency or unjustified boundary change fails conformance. Missing evidence cannot pass. An absent ontology alone is fine when ownership can be established independently.

## Apply the rubric

| Dimension | What to look for |
|---|---|
| Interface clarity | Can callers rely on the contract without knowing private formats, ordering rules or implementation details? |
| Implementation readability | Can a reader follow the main path, state transitions and failures? Inspect files over 500 lines for mixed responsibilities. Separate production files from tests, generated output and dependencies. Size is a signal for inspection. |
| Duplicate logic | Which decisions have multiple owners? Trace the same input through each path to distinguish common syntax from duplicated policy or actual behavioral drift. |
| Dependency inversion | Do core policies depend on abstractions they can use independently of storage, UI, transport or specific vendors? |
| Interface segregation | Can each consumer use or implement just what it needs? Look for unused methods, forwarding wrappers and clients that decode internal state. |
| Dead code | Check real entry points, optional features, registration, public APIs and known external consumers. Distinguish proven unreachable code from code with no known caller. |
| Ontology adherence | Are responsibilities, boundaries and allowed dependencies clear? Trace each decision to its owner. Evaluate the quality of the ownership map itself and how closely the implementation follows it. |

## Ontology adherence

| Score | Evidence in the reviewed scope |
|---|---|
| 10 | Meets 9 and makes future violations difficult. Show how an extension follows the intended path and which contracts or checks protect the boundary. |
| 9 | Responsibilities, boundaries and allowed dependencies are very clearly laid out. Every reviewed decision has a clear owner and there are no violations. |
| 8 | No violations found, but some boundaries are ambiguous, incomplete or require inference. |
| 7 | Boundaries are generally coherent, with isolated ownership violations. |
| 5–6 | Several decisions are misplaced, owners overlap or enforcement is inconsistent. |
| 3–4 | The documented architecture frequently disagrees with the implementation. |
| 0–2 | Responsibilities are largely indistinguishable or ownership is arbitrary. |

An explicit contract in another document or interface can establish clear ownership if the repository lacks an ontology. Explain what establishes it. When evidence is insufficient, mark the dimension unscored and fail the review. Never award 9 solely because you found no violations. State which boundaries you checked and cite the evidence.

## Decide whether the review passes

Give each of the seven dimensions a score out of 10 and a concrete reason. Weight them equally. Pass only if the unrounded mean is at least 9/10, ontology adherence is at least 9/10 on its own, and conformance passes. An ontology score of 8.99 calls for repair even if the other six scores are 10. Apply these criteria independently of other reviewers.

If evidence is insufficient, identify the unscored areas and fail the review. When reviewing for the software factory, set `passed` to your verdict. If the change fails, explain what the implementer needs to repair.

## Report

Include the seven ratings, their reasons, the mean, the conformance verdict and your overall decision. Show the mean to one decimal place. Include the unrounded value if rounding would obscure a failure.

Lead with the most consequential findings. Include file and line references, the behavior or maintenance cost, and the smallest change that clarifies ownership. Note strengths worth preserving. Give the count of files over 500 lines and explain which warrant action. Distinguish reproduced failures from source-based inferences, and summarize verification and coverage limits.

Treat a review as read-only unless the user also asks for changes.
