# Workflow runs

## Software factory

The primary agent can launch workflows by default. Ask it to run the
software factory and describe your goal, constraints and acceptance criteria.
For a dedicated intake conversation, choose **software-factory** in the agent
picker or start `syzygy chat --agent software-factory`.

Both agents receive your message as written. They can discuss a design,
ask a follow-up, or call `launch_workflow` with the agreed scope. The run
appears in the chat when the tool starts it. The outcome returns to that
same conversation.

Explicit tool lists replace the defaults. Include `launch_workflow` in the
list to allow launches. Plan mode disables application tools. Existing
chats keep their settings until you change them.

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
   The factory saves the launch repository's original `ONTOLOGY.md` in the
   run. The planner maps each behavior to one owner path in `ownership`.
   With no map, it must explain how it inferred the boundaries. For changes
   spanning repositories, inspect each additional repository's own rules.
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
   version in `SYZYGY_HOME/skills` takes precedence over the
   [bundled skill](../src/app/definitions/skills/codebase-architecture-review.md#decide-whether-the-review-passes).
   On a changed or removed ontology the factory supplies the original map.
   Both reviewers check the request against that original and inspect the
   actual diff for unplanned behavior. Each returns `conformance.passed` and
   a `conformance.evidence` entry for every key from the ownership plan.
   Missing evidence is returned for correction. A negative verdict sends
   the implementation back for repair even with perfect scores.
5. Each reviewer applies the active skill, writes its full review in
   `report` and sets `passed` to its verdict. The bundled skill asks for a
   seven-dimension mean of at least 9/10 and at least 9/10 for ontology
   adherence itself. The factory displays each review as written and
   trusts the verdict. It does no score calculation. A failed test,
   negative review, failed conformance check or mismatched revision sends
   all three reports to the implementer. All three checks run again after
   repair.
6. The workflow returns the diff summary, revision and verification reports
   to the caller. An external blocker ends the run with a failure report.

The decision compares revision identifiers and verdicts supplied by the
agents. It does not independently hash the workspace or attest test execution.
The migration question governs the declared conversion route. Shell access
remains subject to normal permissions. Phases are instructed to leave live
data, commits, pushes and publication to the operator.

## Register a workflow

The desktop and CLI share the workflow catalog at `SYZYGY_HOME/workflows.json`.
To let another saved agent launch workflows, include `launch_workflow` in its tools list.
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
