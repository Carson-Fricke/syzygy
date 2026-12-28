# Checkpoints, forks and interactive agents

[Evaluation design](evals/README.md) Â· [Runtime contract](evals/runtime.md) Â· [Performance](evals/performance.md) Â· [FCA cutover](evals/fca-cutover.md)

**Engine and desktop contract.** See [branching](../src/runtime/core/engine/src/branching/mod.rs) and [desktop actions](../src/app/src/desktop/branches.rs).

A fork is a chat with a parent and an independent execution lifecycle. A user can branch from a particular turn, steer an agent while it works, or take a finished investigation in a new direction. The desktop and the evaluation runner use the same engine operations.

```text
Implement authentication                       Chat A
â”œâ”€â”€ Investigate passkeys                       Agent 1, owned by A
â”‚   â””â”€â”€ Explore platform authenticators         Chat B, fork of Agent 1
â”‚       â””â”€â”€ Review browser support              Agent 2, owned by B
â””â”€â”€ Try OAuth                                  Chat C, fork of A
    â””â”€â”€ Try OAuth with PKCE                     Chat D, fork of C
```

Stopping A stops its delegated work. B, C, D and Agent 2 can continue. Sending a message to Agent 1 steers its work for A. Sending a message to B starts or continues an independent discussion.

## Runtime invariants

An owned child retains its own parent and never copies the source link. A chat fork inherits the last applicable summary and subsequent messages through its cut. Later delegate results stay with the original execution. Desktop navigation consumes engine relationships and capabilities. Deletion hides a marked branch immediately and startup retries interrupted cleanup.

Capture a durable workspace only after draining external work. The engine rejects active requests, calls and unsettled jobs. PostgreSQL takes the set of conversation holds on one session. Restore joins an identical quiescent copy, rejects a divergent destination and removes newly staged unreferenced files on failure. The host owns the corresponding service snapshot.

## What happens to work in flight?

**One agent, one owner, one delivery.** Nothing subscribes a fork to future events.

| At the selected turn | What happens in the fork |
| --- | --- |
| A delegated agent has already returned | Its result is history. It consumes no new budget. |
| The launch call has returned and its agent is still working | The launch is history. A runtime note explains that the result belongs to the source. The fork can continue immediately. Only the original wakes on completion. |
| A saved progress update is followed by tool calls | Fork ends at the update's text. Earlier tool results stay in history. The calls attached to that update and everything after it stay in the original chat, even if they finish before the click. |
| The model is streaming or a tool is awaiting approval | The latest saved update remains available. Partial text, tool-only replies and unfinished calls cannot be selected as fork points. |
| A tool changes a file later | Both desktop chats use the current workspace. The file can change even though the result is absent from the fork's transcript. |

This lets a branch change direction without a late result changing its context. Durable restore separately resumes a recorded workflow in isolation once external work has settled.

## Three questions for every conversation

| Question | Source of truth | Used for |
| --- | --- | --- |
| Where did it come from? | Immutable parent relationship and, for a fork, the checkpoint | Sidebar, history, provenance and cascading deletion |
| Who owns its execution? | Follow owned links up to the first chat | Scheduling, return routing, supervision, limits, cancellation and cleanup |
| What can the user do now? | Kind, input and completion policies, live state, host permissions and selected position | Composer, steering, resume, configuration and fork actions |

Keep `Kind::Chat`, `Kind::Agent` and `Kind::Workflow`. Give each conversation at most one typed parent. A fork of a fork names its **immediate** source. Preserve the exact source agent even if the UI hides an intermediate workflow.

```rust
enum Parent {
    Owned { conversation: String },
    Fork { conversation: String, through: u64 },
}

// Conversation::relationship() -> Result<Option<Parent>, Error>
// Ordinary chat = None, forked chat = Fork, agent or workflow = Owned.
```

Persist this in the creation record and expose it in the engine's conversation, creation event and tree views. Only `fork` may construct a fork link. Validate its source, access, position and checkpoint identity together. Reject conflicting links, cycles and missing sources at creation. A fork gets its own ID, settings, budget and writable log. It creates no pending return, consumes no delegation slot and sends no completion notice to its source.

### Two traversals, one relationship

| Engine query | For A above | Consumers |
| --- | --- | --- |
| `tree(A)` | A, Agent 1, B, Agent 2, C, D | Navigation, archive and cascading deletion |
| `execution_tree(A)` | A, Agent 1 | Stop, wake, usage, approvals, workflow membership and trial observation |
| `execution_tree(B)` | B, Agent 2 | B's own run and controls |

Both traversals are parent-first and scoped to an authorized namespace. A linked descendant never outlives its source. `agents(root)`, child lookups for delegation, ancestor walks for budgets and every supervisor lookup follow ownership. Filtering out chat rows **after** a structural walk would still leak Agent 2 into A.

Migrate existing execution callers to the explicit query before exposing forks. In particular audit [agent enumeration](../src/runtime/core/engine/src/agents/mod.rs), [scope and supervision](../src/runtime/core/engine/src/turn.rs), [workflow admission](../src/runtime/core/engine/src/admission.rs), [workflow job tracking](../src/runtime/core/engine/src/workflows/ledger.rs) and [app recovery](../src/app/src/chats.rs). Test the equivalent Python callers during the [FCA cutover](evals/fca-cutover.md).

## Engine API and module boundary

```rust
let checkpoint = engine.checkpoint("chat", position)?;
engine.fork(&checkpoint, "branch")?;

let saved = engine.durable_checkpoint(host_bytes)?;
let snapshot = DurableCheckpoint::decode(&saved.encode()?, &saved.digest()?)?;
fresh_engine.restore(&snapshot)?;
```

The linked cut is inclusive. The destination ID is the idempotency key. Retrying the same cut and ID reuses the branch. The app calls `fork_configured` to validate settings and authority. Neither capture nor publication dispatches a model or tool.

```text
src/runtime/core/engine/src/
    branching/
        mod.rs        relationships, capabilities, linked cuts and publication
        history.rs    immutable prefixes and prior tool correlations
        snapshot.rs   isolated workspace capture and restore
    conversations.rs  tree traversals, tombstones and cascading removal
```

Keep these operations in the engine. Storage owns atomic persistence, immutable history and retention. Hosts supply workspace and service snapshot capabilities. The desktop and `runtime::evals` are independent consumers. The optimizer calls evals. No engine dependency on an evaluation suite or optimizer is needed.

The engine names its [context summary](../src/runtime/core/engine/src/compaction.rs) `CompactionCheckpoint`. Existing compaction records keep their on-disk format. A summary alone cannot restore execution.

### Checkpoint lifetime and restore scope

- **Linked** is the default. Keep the source and inclusive log position. Resolve immutable history directly from the source, including any earlier fork boundaries. A fork adds a small fixed number of records regardless of history size. Source deletion invalidates linked handles and removes all dependent forks.
- **Durable** explicitly materializes a self-contained snapshot of the required state, including any inherited history and attachment bytes, under its own retention policy. A restored root lives in a separate execution scope. Retaining provenance confers no execution or deletion authority over that root. Use this for reproducible studies across source deletion or independent stores.

The durable format captures a dedicated engine workspace, attachment bytes and opaque host bytes. The host supplies any filesystem, fixture and external service state. There is no action to detach a linked fork.

### What a checkpoint guarantees

| Mode | What the branch inherits | What the caller must see |
| --- | --- | --- |
| Conversation | Visible history and compatible context through the selected turn, including referenced files | **Uses current workspace**. Subsequent file edits may be visible to both chats. |
| Workspace | Conversation state plus an isolated workspace restored by the host | Exact snapshot identity and the isolation the host actually provides |
| Experiment | A consistent execution boundary, isolated workspace or immutable fixture, and every required host dependency | Reproducible inputs, declared nondeterminism and explicit restrictions on effects |

Chats and authorized agents support forks at completed turns and at the text of a saved progress update. During an active turn, Copy and Fork appear below the latest saved update. A new tool batch without text leaves that selection in place. When a final answer arrives, the actions move to it.

The engine saves each reply together with its request end. At that exact boundary, a fork through an update reads the reply as text only. Both the transcript and model history omit its tool requests and native replay data. A position inside a stream, tool exchange or approval is still invalid. Never silently change a requested position or downgrade an isolation requirement.

**For a conversational fork**, reconstruct the transcript and model context at the cut using the configuration effective there. Revalidate the new chat's tools, model and permissions under the current host. Keep the agent's visible investigation when forking an agent. Drop its assignment as an active obligation, workflow binding, private instructions, completion contract and return address. Never copy credentials, approvals, pending jobs, live provider continuations or tool dispatch rights. Preserve completed tool results as history. The new chat waits for its first input.

**For an experiment**, take a consistent cut across the owned execution tree. Record per-conversation positions, resolved definitions, workflow phase and attempt, configuration, host snapshot references, clock, random state and effect policy. Require a quiescent boundary with no ambiguous calls, pending approvals or unreconciled jobs. Capture resumable work such as the next phase to schedule. Restore into a fresh, empty private workspace. Retain logical IDs inside that store to preserve correlations and workflow references. Keep external effect identities for reconciliation only. Refuse unsupported state before dispatch. A host that cannot restore a service must use a declared fixture or run from the beginning.

### History and persistence

The logical transcript is an immutable prefix followed by branch-local entries. The runnable state comes from the branch's own creation and restored state. A source cancellation, completed assignment or old input in the transcript must never wake or end the new chat. Keep source references qualified by namespace, conversation and position. Local invocation IDs can repeat. Rebuild model input from the selected prefix when a provider continuation is unsafe.

- Read through the pinned position of each linked ancestor, including attachments and compaction data. A fork of B can reference B's earlier prefix plus a bounded range of B's own entries. Cache or flatten long chains without changing visible order. No per-fork copy of the full source log.
- Keep the existing [storage creation body](../src/runtime/core/storage/src/log.rs) and [PostgreSQL parent index](../src/runtime/adapters/postgres/src/log.rs) for owned links. Encode the fork source and checkpoint in reserved creation metadata. Decode either representation into the single typed parent. Reject mixed representations and caller-supplied reserved fields. Old unparented chats and owned children keep their meaning. Guard new writes until all readers understand fork history.
- Publish the new creation record, prefix reference and initial state atomically. Serialize publication against deletion. If the source is already marked for deletion, reject a new fork. If the fork wins, deletion includes it. Clean up abandoned staged snapshots after a crash.
- Linked reads need no additional history reference counts. Preserve source files while the source exists. Delete descendants first and use the existing [file cleanup](../src/runtime/core/engine/src/files.rs). A durable snapshot independently owns its copied data. Never treat a durable snapshot as a live worker.

## Desktop interaction

Show forks under their source with a branch icon, the source turn and a **Go to source** action when available. Restore the hierarchy on reopen. Keep separate drafts, titles, settings and busy state. A visible fork keeps its normal composer even when nested beneath an agent. Replace the [sidebar's assumption about child rows](../src/app/src/desktop/sidebar.rs) and [composer's parent check](../src/app/src/desktop/composer.rs) with typed rows and capability checks.

Expose `engine.capabilities(conversation, position)` with `can_message`, `can_steer`, `can_stop`, `can_resume`, `can_configure` and `can_fork`. Include reasons for disabled actions. Use the same [agent input admission](../src/runtime/core/engine/src/admission.rs) that already produces `TreeEntry.accepts_input`. Evaluate the selected position for forking and current state for live actions. Recheck host policy and lifecycle on submission. If a turn finishes while the user types, keep the draft and offer the valid follow-up actions.

| Selected conversation | Composer and actions |
| --- | --- |
| Chat, including a fork | Send normally, steer a running turn, stop owned work, resume, configure or fork when allowed. |
| Active conversational agent | Send directly to that agent. Keep its assignment, owner, tools, permission ceiling and return route. |
| One-shot agent | Offer an answer while it is waiting for operator input and the host allows it. Otherwise show progress. |
| Completed agent | Show its result. Offer **Fork as chat** at a valid cut. Offer **Continue task** only when the owner supports a new term or workflow revisit. |
| Workflow | Use the workflow's steering contract. Respect phase, attempt and epoch checks. |

Change the [ordinary delegate default](../src/app/definitions/agents/mod.rs) for interactive app sessions to `InputKind::Conversation` with `CompletionMode::Text`. Accept steering until completion and still finish automatically on a final text response. Permission to initiate a question remains a separate tool grant. Preserve explicit one-shot, workflow and unattended policies. An eval host can prohibit human input entirely.

Deliver through `Engine::send` with the selected agent ID and a stable message ID. Preserve workflow targeting checks where required. Refresh the agent and wake its owning run if idle. Join an existing run if busy. Keep approvals and provider setup under the [existing delegate driver](../src/app/src/chats.rs). A user message should never start a second root driver for that agent. A permitted wait for an answer must survive restart. A terminal agent cannot be reopened by sending a late message.

### Archive and deletion

| Action | Semantics |
| --- | --- |
| **Archive** | Hide the chat and its structural descendants together. Restore them together without losing their history. |
| **Delete** | Preview the number of affected forks and confirm. Cancel and remove the entire structural subtree including forks, owned agents and workflow nodes. Deleting B leaves A and C intact. Deleting A removes all six conversations in the example. |

**Stop** follows execution ownership. **Delete** follows ancestry. Use the structural traversal for marking, cancellation during deletion, turn holds and removal in the [deletion path](../src/runtime/core/engine/src/conversations.rs). Hide all affected chats as soon as deletion is marked, fence fork creation against deletion, and retry interrupted removal from the leaves. Reconfirm if the preview changed. Durable snapshots live outside this tree.

## What fits in one Syzygy change

Deliver the desktop experience and its engine support together. A user should be able to steer a delegate, fork its result, reopen the branch and delete the source safely. Keep three reviewable steps within that change.

| Step | Scope | Check before proceeding |
| --- | --- | --- |
| 1. Relationships and input | Typed parent views, execution traversal, capabilities, messaging and driver handoff | Existing logs load. Steering and stop affect only the intended work. |
| 2. Persistent conversational forks | Checkpoint and fork operations, shared prefixes, file retention, compaction and deletion recovery | Memory and PostgreSQL pass the same restart, race and retention tests. |
| 3. Desktop integration | Turn action, nested chat and agent views, drafts, archive, cascading deletion | Reopen a nested fork and finish the user journey above. |

The [evaluation runner](evals/README.md#running-a-paired-study) uses isolated host snapshots and workflow restoration. A conversational checkpoint makes no promise to roll back a filesystem, service or external job.

## Acceptance scenarios

1. Reopen the example tree after restart. A sees Agent 1 as owned work. B sees only Agent 2. Neither scheduling nor usage crosses the fork boundary.
2. Steer Agent 1 during a request. It receives the message once and returns one result to A. Race input against completion, reject stale workflow input and verify that a one-shot answer is admitted only while requested.
3. Fork a completed agent and a compacted chat. Continue both source and fork. Check transcript order, model input, attachments and absence of duplicate tool effects. A later source edit cannot change the prefix.
4. Archive, restore and delete A. Every linked descendant disappears. Repeat with concurrent creation, an active turn and a restart mid-delete. Verify a durable checkpoint can restore after deletion.
5. Run two isolated workflow forks from one checkpoint. Compare an unchanged branch with full execution before testing an edit. Reject an unsupported service snapshot or an earlier incompatible change. No trial appears in the desktop or wakes the source.
