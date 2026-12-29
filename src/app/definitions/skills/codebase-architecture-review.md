---
name: codebase-architecture-review
description: Audit architectural ownership and score a repository, subsystem or changed scope against the user's 9/10 rubric. Use for architecture assessments, ontology conformance and software factory architecture reviews. A routine change review alone does not call for this assessment.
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

## Report

Give each dimension a score out of 10 with a concrete reason. For comparability, default to an equal-weight mean rounded to one decimal and disclose that choice. The original criteria specify the 9/10 benchmark without weights. If evidence is insufficient, identify the unscored areas and qualify any partial score.

Lead with the most consequential findings. Include file and line references, the behavior or maintenance cost, and the smallest change that clarifies ownership. Note strengths worth preserving. Give the count of files over 500 lines and explain which warrant action. Distinguish reproduced failures from source-based inferences, and summarize verification and coverage limits. A passing architecture review requires conformance and the unrounded six-dimension mean to reach the requested benchmark. No score offsets a failed or unverified boundary.

Treat a review as read-only unless the user also asks for changes.
