# Workflow runs

## Software factory

Select **software-factory** in the desktop agent picker and choose **Apply**.
Give it the goal, constraints and acceptance criteria in one message. You can
discuss design first and ask intake to launch with the decisions from the
conversation. For a self-contained assignment, use a direct command.

```text
/software-factory Fix long titles in the workspace footer. Keep the workspace name visible and add a regression test.
```

“Use the software factory workflow to …” and “Run the software factory
workflow: …” also start a run directly. Only the supplied goal goes to the
planner on this path. The command and run are recorded together, and the
chat receives the result. A chat without **Launch workflows** cannot execute
these commands. A missing grant or second account stops the launch before
the coding model gets the request.

The built-in agent and workflow work without a catalog file. A saved
`primary` supplies the provider, model, permissions and any explicit harness
or reasoning setting. The factory otherwise selects the model's native
harness and **Extra high** reasoning, falling back to **High** or the
provider default when unsupported. The default primary uses ChatGPT.
A saved `software-factory` agent overrides intake. The workflow ID is reserved.

Both accounts need to be connected. With a GPT primary the second reviewer
uses **Claude Opus 5.6** through **Claude Subscription**. With a Claude
primary it uses **GPT-6.3-Astra** through **ChatGPT**. The second provider
receives the review assignment, project context and files its reviewer reads.
The workflow checks for an account locally at launch. Actual model access
is checked by the provider when the reviewer runs.

The intake agent can inspect files, discuss a design and call
`launch_workflow`. Only the implementation role has file-edit tools.
The test runner can run shell commands under the workspace permission policy.
Planning and both reviewers use read-only file and search tools. The
migration question waits for an operator reply.

1. The planner specifies the target interfaces, ownership, consumers, data
   impact and acceptance checks. Most work goes directly to implementation.
2. If the planner or implementer identifies a required data conversion,
   open the migration question in the run. After reviewing the proposed
   scope, reply **approve migration** on the requesting agent to proceed.
   Any other reply declines the proposal. Only an actual answer to that
   attempt's question can authorize this route. A declined run stops.
3. The implementer replaces the interfaces, removes retired code, migrates
   consumers and rebuilds. Build failures return to the same conversation.
4. A fresh test runner and two independent reviewers check the same revision
   in parallel. Both reviewers see the runner's tool names and statuses.
   Each receives the complete `codebase-architecture-review` skill. A saved
   version in `SYZYGY_HOME/skills` overrides the bundled rubric.
5. Each reviewer must pass the change and score the changed scope at least
   **9/10**. The workflow calculates each mean separately, weighting the six
   dimensions equally. Every score requires a concrete reason. The decision
   uses the unrounded mean. The run pane shows one decimal place. A failed
   test, failed or low-scoring review, or mismatched revision sends all three
   reports to the implementer. All three checks run again after repair.
6. The workflow returns the diff summary, revision and verification reports
   to the caller. An external blocker ends the run with a failure report.

The decision compares revision identifiers and verdicts supplied by the
agents. It does not independently hash the workspace or attest test execution.
The migration question governs the declared conversion route. Shell access
remains subject to normal permissions. Phases are instructed to leave live
data, commits, pushes and publication to the operator.

## Register a workflow

The desktop and CLI share the workflow catalog at `SYZYGY_HOME/workflows.json`.
Give the intake agent the `launch_workflow` tool in its saved tools list.
Agents that execute phases are referenced by name from the active agent catalog.
An executor receives the phase assignment, input values and a scoped
`complete_phase` tool. Each completion selects one named route. Its result
becomes the value delivered to each destination port on that route.

This sample uses saved agents named `research` and `reviewer`. Both can
run with read-only permissions. Give them a delegation budget of zero if
they work alone.

```json
{
  "verify": {
    "version": "1",
    "title": "Independent checks",
    "initial": "dispatch",
    "phases": [
      {"name": "dispatch", "routes": {"start": ["sources", "review"]}},
      {
        "name": "sources",
        "agent": "research",
        "assignment": "Check the sources. Include your findings in report.",
        "routes": {"submit": ["done.sources"]}
      },
      {
        "name": "review",
        "agent": "reviewer",
        "assignment": "Check the claims independently. Include your findings in report.",
        "routes": {"submit": ["done.review"]},
        "display": {"label": "Check claims", "routes": {"submit": "Reviewed"}}
      },
      {"name": "done", "inputs": ["sources", "review"], "outcome": "completed"}
    ],
    "feeds": [
      {
        "publisher": {"phase": "sources"},
        "subscriber": {"phase": "review"},
        "projection": "tool_activity"
      }
    ]
  }
}
```

Ask the intake agent to launch `verify` with an input object containing the
material to check. The two phases run independently. Only the two final
results satisfy the join. Selecting a feed shows deliveries, which do not prove
that a model has already read them.

- A phase without an agent or terminal outcome forwards its named inputs
  through its single route. Use an engine `Extension` for custom computation.
- An agent phase can have multiple routes, including routes to itself or
  an earlier phase. Set `reuse` to true to continue the executor conversation
  on a new attempt. Each attempt has independent ports and feed cursors.
- Set the workflow's `budget` to reserve delegation capacity for agents
  with their own delegates. The runtime checks the caller's budget as well.
- A phase can define a `participants` object keyed by local role. Each value
  has an `agent`, an `assignment` and optional `message_targets` naming peers
  or `$root`. To select a participant in a feed endpoint add `participant`
  beside `phase`. The app supports `tool_activity`, which shares tool names
  and result status. Embedders can implement `Extension::project_activity`
  to expose other summaries.
- Keep version strings distinct when changing a workflow. An in-progress run
  requires its registered version to resume. New runs save their graph in the
  launch record. A pre-existing run with no matching definition can show only
  recorded attempts and relationships.

## Inspect from an embedding host

`Engine::workflow_graph(run_id, None)` reads the live projection. Supply
`Some(position)` from a milestone to inspect the inclusive ledger prefix.
The engine replays accepted completions with its existing graph implementation.
The projection includes the definition, positions, pending ports, attempts,
operator questions, participants, feeds, deliveries and direct messages.
Each cursor belongs to one run. Agent positions are local to their conversation.

Subscription records bind concrete publisher and reader attempts. A delivery
writes its incoming message and cursor receipt in one conditional append. A
publisher closing leaves an independent reader free to finish. Closing the
reader ends delivery. Resume through the existing chat execution path after
a restart. Viewing history never starts a worker.
