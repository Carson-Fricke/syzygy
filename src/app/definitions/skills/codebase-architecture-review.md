---
name: codebase-architecture-review
description: Review and score a codebase's architecture out of 10 using the user's 9/10 rubric. Use for architecture scorecards and assessments of how clean, readable, and well factored a repository or subsystem is. A routine change review alone does not call for this assessment.
---

# Codebase architecture review

## Original criteria

> Please read through the codebase and identify how clean, readable and strong it is. Any files over 500 lines are suspect. Any dead code is suspect. A 9/10 codebase has clear interfaces, highly readable implementations, no duplicate logic, dependency inversion and interface segregation adhered to throughout.

## Apply the rubric

Identify the scope and revision reviewed, including relevant local changes. Trace representative behavior from real callers through interfaces to implementations. Check what other applications consume before concluding code is unused. For Syzygy, include FCA when available and account for providers that can be used independently.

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

Lead with the most consequential findings. Include file and line references, the behavior or maintenance cost, and the smallest change that clarifies ownership. Note strengths worth preserving. Give the count of files over 500 lines and explain which warrant action. Distinguish reproduced failures from source-based inferences, and summarize verification and coverage limits.

Treat a review as read-only unless the user also asks for changes.
