//! Sub-agents on the in-memory log: spawning and its limits, completion on
//! text and through the completion tool with repairs, a completion a dead
//! worker left undone, operator questions and the input policy, cancelling a
//! subtree, messages between agents, and the tree view.

mod control;
mod support;

use std::{sync::Arc, time::Duration};

use control::{Fixture, assignment, fixture, fixture_with, one_shot};
use serde_json::{Map, Value, json};
use support::lock;
use syzygy_runtime_contracts::{
    MessageDirection,
    session::{MessageContent, SessionMessage},
};
use syzygy_runtime_engine::{
    Activity, Agent, AgentMessage, CompletionMode, Ended, Error, InputKind, Kind, Launch,
    Lifecycle, Spawn, Worker, WorkerOptions,
};
use syzygy_runtime_storage::{Log, MemoryLog, NewEntry, Write};

fn memory() -> Arc<dyn Log> {
    Arc::new(MemoryLog::default())
}

fn spawn(f: &Fixture, caller: &str, id: &str, spec: Agent) -> Result<String, Error> {
    let spawned = f.engine.spawn(
        caller,
        Spawn {
            id: Some(id.into()),
            spec,
            assignment: assignment("Help with the task."),
        },
    )?;
    Ok(spawned.id)
}

/// The chat spawns a one-shot researcher through the tool and waits for it.
fn researcher(f: &Fixture) -> String {
    f.chat("chat");
    f.script.reply(
        "r1",
        "Delegating.",
        &[(
            "c1",
            "spawn",
            r#"{"role": "researcher", "task": "Find the answer.", "kind": "one_shot", "allowed_tools": ["echo", "missing"]}"#,
        )],
    );
    f.script.reply("r2", "Waiting for the researcher.", &[]);
    f.engine
        .send("chat", "input-1", "Research it", Value::Null)
        .unwrap();
    assert_eq!(f.turn("chat").ended, Ended::Waiting);
    f.handle("chat", "c1")
}

#[test]
fn spawning_answers_at_once_and_the_child_starts_with_its_assignment() {
    let f = fixture(memory());
    let child = researcher(&f);
    let result = f.result("chat", "result:c1");
    assert_eq!(result["sub_agent_id"], child.as_str());
    assert_eq!(result["status"], "pending");
    assert_eq!(result["pending"], json!({"handle": child, "kind": "agent"}));
    assert_eq!(
        result["dropped_tools"],
        json!(["missing"]),
        "a child gets no tool its caller lacks"
    );
    assert_eq!(f.answers("chat", "result:c1").as_deref(), Some("call:c1"));
    assert_eq!(
        f.entry("chat", &format!("pending:{child}"))["call_id"],
        "c1"
    );

    let conversation = f.engine.conversation(&child).unwrap();
    assert_eq!(
        (conversation.kind, conversation.parent.as_deref()),
        (Kind::Agent, Some("chat"))
    );
    let spec = Agent::assignment(&conversation).unwrap();
    assert_eq!(spec.config.spec().name, "researcher");
    assert_eq!(spec.config.spec().input, InputKind::OneShot);
    assert_eq!(spec.config.spec().completion, Some(CompletionMode::Text));
    assert_eq!(spec.config.tool_allowance(), Some(vec!["echo".to_owned()]));
    assert_eq!(spec.returns_to.as_deref(), Some("chat"));
    assert_eq!(spec.call.as_deref(), Some("c1"));
    assert_eq!(
        f.texts(&child),
        [("assignment".to_owned(), "Find the answer.".to_owned())]
    );
    assert_eq!(f.engine.activity(&child).unwrap(), Activity::Runnable);
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Waiting);
}

#[test]
fn spawn_limits_hold_depth_active_children_and_budget() {
    let f = fixture_with(memory(), |settings| {
        settings.max_depth = 2;
        settings.max_children = 2;
    });
    f.chat("chat");
    let a = spawn(&f, "chat", "a", one_shot("lead", 10)).unwrap();
    let b = spawn(&f, &a, "b", one_shot("helper", 6)).unwrap();
    let c = spawn(&f, &b, "c", one_shot("helper", 0)).unwrap();
    let deep = spawn(&f, &c, "d", one_shot("helper", 0));
    assert!(
        matches!(&deep, Err(Error::Invalid(message)) if message == "sub-agent depth exceeds the maximum of 2"),
        "{deep:?}"
    );

    let over = spawn(&f, &a, "e", one_shot("helper", 5));
    assert!(
        matches!(&over, Err(Error::Invalid(message)) if message.contains("exceeds the 4 its parent has left")),
        "{over:?}"
    );
    let e = spawn(&f, &a, "e", one_shot("helper", 4)).unwrap();
    let crowded = spawn(&f, &a, "f", one_shot("helper", 0));
    assert!(
        matches!(&crowded, Err(Error::Invalid(message)) if message == "maximum of 2 active children reached"),
        "{crowded:?}"
    );
    // A child that ended frees its place and its budget.
    f.engine.cancel_tree(&e).unwrap();
    spawn(&f, &a, "f", one_shot("helper", 4)).unwrap();

    // Through the tool, a refusal is a failure the model reads.
    spawn(&f, "chat", "z", one_shot("lead", 0)).unwrap();
    f.script.reply(
        "r1",
        "Spawning.",
        &[
            ("c1", "spawn", r#"{"role": "analyst", "task": "Look."}"#),
            (
                "c2",
                "spawn",
                r#"{"role": "analyst", "task": "Look.", "kind": "sometimes"}"#,
            ),
            (
                "c3",
                "spawn",
                r#"{"role": "analyst", "task": "Look.", "delegated_budget": -1}"#,
            ),
        ],
    );
    f.script.reply("r2", "Done.", &[]);
    f.engine.send("chat", "input-1", "Go", Value::Null).unwrap();
    f.turn("chat");
    let denied = f.result("chat", "result:c1");
    assert_eq!(denied["failure"]["kind"], "denied");
    assert_eq!(denied["failure"]["code"], "children");
    assert_eq!(denied["failure"]["certainty"], "not_started");
    assert_eq!(
        f.result("chat", "result:c2")["failure"]["kind"],
        "invalid_arguments",
        "the advertised schema checks the kind first"
    );
    assert_eq!(
        f.result("chat", "result:c3")["failure"]["message"],
        "delegated_budget must be a non-negative integer"
    );

    // The host's policy refuses first.
    *lock(&f.host.refused) = Some("forbidden".into());
    let refused = spawn(&f, &b, "g", one_shot("forbidden", 0));
    assert!(
        matches!(&refused, Err(Error::Invalid(message)) if message.contains("unknown sub-agent role")),
        "{refused:?}"
    );
}

#[test]
fn a_text_reply_completes_a_one_shot_child_and_wakes_its_caller() {
    let f = fixture(memory());
    let child = researcher(&f);
    f.script.reply("r3", "The answer is 42.", &[]);
    let outcome = f.turn(&child);
    assert_eq!((outcome.ended, outcome.requests), (Ended::Completed, 1));
    let end = f.entry(&child, "status:end");
    assert_eq!(end["state"], "completed");
    assert_eq!(end["result"], json!({"summary": "The answer is 42."}));
    assert_eq!(f.engine.agent(&child).unwrap().status, Lifecycle::Completed);
    assert_eq!(f.engine.activity(&child).unwrap(), Activity::Cancelled);

    let back = format!("return:{child}");
    assert_eq!(
        f.answers("chat", &back),
        Some(format!("pending:{child}")),
        "the result answers the pending entry"
    );
    let texts = f.texts("chat");
    let (_, text) = texts.iter().find(|(id, _)| *id == back).unwrap();
    assert_eq!(
        text,
        &format!("Sub-agent researcher ({child}) ended: completed.")
    );
    assert_eq!(
        f.result("chat", &back)["result"]["summary"],
        "The answer is 42."
    );
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Runnable);

    f.script.reply("r4", "The researcher found 42.", &[]);
    assert_eq!(f.turn("chat").ended, Ended::Idle);
    assert!(
        f.seen()
            .iter()
            .any(|text| text.contains("The answer is 42."))
    );
    assert_eq!(
        f.turn(&child).requests,
        0,
        "a completed child never runs again"
    );
}

#[test]
fn a_host_spawn_from_a_tool_of_the_running_turn_keeps_the_turn_going() {
    let f = fixture(memory());
    f.chat("chat");
    f.script
        .reply("r1", "Delegating by hand.", &[("c1", "delegate", "{}")]);
    f.script.reply("r2", "Waiting for the helper.", &[]);
    f.engine
        .send("chat", "input-1", "Delegate it", Value::Null)
        .unwrap();
    let outcome = f.turn("chat");
    assert_eq!(
        (outcome.ended, outcome.requests),
        (Ended::Waiting, 2),
        "the host's pending entry is not another worker's turn"
    );
    let texts = f.texts("chat");
    let (_, text) = texts.iter().find(|(id, _)| id == "result:c1").unwrap();
    assert!(text.contains("Delegated to helper-c1."), "{text}");
    assert_eq!(f.entry("chat", "pending:helper-c1")["call_id"], "");
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Waiting);

    f.script.reply("r3", "Helped.", &[]);
    assert_eq!(f.turn("helper-c1").ended, Ended::Completed);
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Runnable);
}

#[test]
fn explicit_completion_is_validated_and_a_prose_ending_is_repaired() {
    let f = fixture(memory());
    f.chat("chat");
    let mut spec = Agent::task("auditor", InputKind::OneShot);
    spec.completion = Some(CompletionMode::Explicit);
    spec.contract = json!({"type": "object", "properties": {"answer": {"type": "integer"}}});
    let spec = Agent::bind(Arc::new(spec).default_config());
    let auditor = spawn(&f, "chat", "auditor", spec).unwrap();

    f.script.reply("r1", "I think it is 42.", &[]);
    let start = f.clock.millis();
    let outcome = f.turn(&auditor);
    let Ended::Scheduled(at) = outcome.ended else {
        panic!("{:?}", outcome.ended);
    };
    let status = f.entry(&auditor, "status:1");
    assert_eq!(status["state"], "retry");
    assert_eq!(status["failure"]["kind"], "completion_required");
    assert_eq!(status["at"], start + 30_000);
    assert_eq!(
        Activity::Scheduled(at),
        f.engine.activity(&auditor).unwrap()
    );
    assert!(
        f.texts("chat").is_empty(),
        "a completion repair is not reported to the caller"
    );
    assert_eq!(
        f.turn(&auditor).requests,
        0,
        "the repair waits for its time"
    );

    f.clock.advance(Duration::from_secs(30));
    f.script.reply(
        "r2",
        "Completing.",
        &[("c1", "complete", r#"{"completion": {"guess": 42}}"#)],
    );
    f.script.reply(
        "r3",
        "Completing properly.",
        &[("c2", "complete", r#"{"completion": {"answer": 42}}"#)],
    );
    let outcome = f.turn(&auditor);
    assert_eq!((outcome.ended, outcome.requests), (Ended::Completed, 2));
    let seen = texts_of_request(&f, 1);
    assert!(seen.iter().any(|text| text.contains(
        "Automatically continuing this task: The turn ended without an accepted explicit completion."
    )));
    let rejected = f.result(&auditor, "result:c1");
    assert_eq!(rejected["failure"]["message"], "completion needs an answer");
    assert_eq!(rejected["failure"]["certainty"], "not_started");
    let accepted = f.result(&auditor, "result:c2");
    assert_eq!(accepted["terminal"], true);
    assert_eq!(accepted["result"], json!({"answer": 42}));
    assert_eq!(
        f.texts(&auditor)
            .iter()
            .find(|(id, _)| id == "result:c2")
            .unwrap()
            .1,
        "Completion recorded; the result was delivered to the caller."
    );
    assert_eq!(
        f.entry(&auditor, "status:end")["result"],
        json!({"answer": 42})
    );
    let back = format!("return:{auditor}");
    assert_eq!(f.result("chat", &back)["result"], json!({"answer": 42}));
    assert_eq!(f.answers("chat", &back), Some(format!("pending:{auditor}")));

    // A conversation agent that answers in prose stays open.
    let mut spec = Agent::task("partner", InputKind::Conversation);
    spec.contract = json!({"type": "object"});
    let spec = Agent::bind(Arc::new(spec).default_config());
    let partner = spawn(&f, "chat", "partner", spec).unwrap();
    f.script.reply("r4", "Happy to help.", &[]);
    assert_eq!(f.turn(&partner).ended, Ended::Idle);
    assert_eq!(f.engine.agent(&partner).unwrap().status, Lifecycle::Running);
}

#[test]
fn a_completion_a_dead_worker_left_undone_runs_on_the_next_turn() {
    let f = fixture(memory());
    f.chat("chat");
    let scout = spawn(&f, "chat", "scout", one_shot("scout", 0)).unwrap();
    // What a worker leaves when it dies after committing the final reply
    // and before ending the agent.
    let mut result = Map::new();
    result.insert("invocation".into(), "4".into());
    result.insert("profile".into(), "test-profile".into());
    let content =
        MessageContent::new("Found it: 7.", "model", None, Some(result), Vec::new()).unwrap();
    let reply =
        SessionMessage::new("reply:4", MessageDirection::Outgoing, Arc::new(content), 0).unwrap();
    let mut body = serde_json::to_value(&reply).unwrap();
    body.as_object_mut().unwrap().remove("position");
    let entries = [
        NewEntry::new(
            "model:4",
            "model",
            json!({"invocation": "4", "through": 3, "snapshot": "sha256:0","binding":{"provider":"test-profile","account":"test-connection","model_id":"test-profile"}, "profile": "test-profile"}),
        ),
        NewEntry::new("reply:4", "message", json!({"message": body, "data": null}))
            .with("direction", "outgoing")
            .with("source", "model"),
        NewEntry::new(
            "model:4:end",
            "model.end",
            json!({"invocation": "4", "outcome": "completed", "reply": "reply:4"}),
        )
        .answering("model:4"),
    ];
    let write = Write {
        conversation: &scout,
        after: Some(3),
        entries: &entries,
    };
    f.log.append("tests", &[write]).unwrap();
    assert_eq!(
        f.engine.activity(&scout).unwrap(),
        Activity::Runnable,
        "the undone completion is work"
    );

    let mut worker = Worker::new(f.engine.clone(), WorkerOptions::default()).unwrap();
    let ran = worker.step(Duration::from_millis(50)).unwrap();
    let outcome = ran
        .into_iter()
        .find(|ran| ran.conversation == scout)
        .unwrap()
        .result
        .unwrap();
    assert_eq!((outcome.ended, outcome.requests), (Ended::Completed, 0));
    assert_eq!(
        f.entry(&scout, "status:end")["result"],
        json!({"summary": "Found it: 7."})
    );
    assert_eq!(
        f.answers("chat", "return:scout").as_deref(),
        Some("pending:scout")
    );
    assert_eq!(f.script.count(), 0, "no request was repeated");
}

fn texts_of_request(f: &Fixture, index: usize) -> Vec<String> {
    control::texts_of(&f.script.requests()[index])
}

#[test]
fn operator_questions_pause_an_agent_whose_input_policy_admits_the_answer() {
    let f = fixture(memory());
    f.chat("chat");
    let analyst = spawn(&f, "chat", "analyst", one_shot("analyst", 0)).unwrap();
    let unsolicited = f.engine.send(&analyst, "op-1", "Hurry up.", Value::Null);
    assert!(
        matches!(&unsolicited, Err(Error::InputRejected(message)) if message == "sub-agent analyst is not accepting input"),
        "{unsolicited:?}"
    );

    f.script.reply(
        "r1",
        "I need to ask.",
        &[
            (
                "c1",
                "ask",
                r#"{"message": "Which dataset?", "reason": "two match"}"#,
            ),
            ("c2", "echo", r#"{"text": "skipped"}"#),
        ],
    );
    let outcome = f.turn(&analyst);
    assert_eq!(outcome.ended, Ended::NeedsInput);
    let asked = f.result(&analyst, "result:c1");
    assert_eq!(asked["question"], "Which dataset?");
    assert_eq!(asked["subAgentId"], "analyst");
    assert_eq!(
        f.result(&analyst, "result:c2")["failure"]["kind"],
        "skipped"
    );
    assert_eq!(f.entry(&analyst, "status:1")["state"], "needs_input");
    let node = f.engine.agent(&analyst).unwrap();
    assert_eq!(
        (
            node.status,
            f.engine.tree_entry(&analyst).unwrap().accepts_input
        ),
        (Lifecycle::NeedsInput, true)
    );

    f.engine
        .send(&analyst, "op-2", "Use the 2024 logs.", Value::Null)
        .unwrap();
    assert!(
        !f.engine
            .send(&analyst, "op-2", "Use the 2024 logs.", Value::Null)
            .unwrap()
            .new,
        "a repeated answer joins the first"
    );
    let node = f.engine.agent(&analyst).unwrap();
    assert_eq!(
        (
            node.status,
            f.engine.tree_entry(&analyst).unwrap().accepts_input
        ),
        (Lifecycle::Running, false)
    );
    assert!(
        f.engine
            .send(&analyst, "op-3", "More.", Value::Null)
            .is_err()
    );
    f.script.reply("r2", "With the 2024 logs: 42.", &[]);
    assert_eq!(f.turn(&analyst).ended, Ended::Completed);

    // A conversation agent accepts input any time until it ends.
    let partner = spawn(
        &f,
        "chat",
        "partner",
        Agent::new("partner", InputKind::Conversation),
    )
    .unwrap();
    f.engine
        .send(&partner, "op-4", "Also check the tests.", Value::Null)
        .unwrap();

    // Asking is refused while asynchronous returns are pending.
    f.script.reply(
        "r3",
        "Submitting, then asking.",
        &[
            ("c3", "submit", "{}"),
            ("c4", "ask", r#"{"message": "Shall I wait?"}"#),
        ],
    );
    f.script.reply("r4", "Waiting for the job.", &[]);
    f.turn(&partner);
    let refused = f.result(&partner, "result:c4");
    assert_eq!(refused["failure"]["kind"], "pending_returns");
    assert_eq!(f.engine.agent(&partner).unwrap().status, Lifecycle::Running);

    // A workflow run takes steering, not operator input.
    let run = f
        .engine
        .launch("chat", Launch::new("review", json!({})))
        .unwrap()
        .id;
    assert!(matches!(
        f.engine.send(&run, "op-5", "Hello", Value::Null),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn cancelling_a_subtree_cancels_every_descendant_and_answers_their_callers() {
    let f = fixture(memory());
    f.chat("chat");
    let a = spawn(&f, "chat", "a", one_shot("lead", 0)).unwrap();
    let b = spawn(&f, &a, "b", one_shot("helper", 0)).unwrap();
    let other = spawn(&f, "chat", "other", one_shot("bystander", 0)).unwrap();

    assert_eq!(f.engine.cancel_tree(&a).unwrap(), ["a", "b"]);
    for id in [&a, &b] {
        assert_eq!(f.entry(id, "status:end")["state"], "cancelled");
        assert_eq!(f.entry(id, "control:cancel")["action"], "cancel");
        assert_eq!(f.engine.activity(id).unwrap(), Activity::Cancelled);
        assert_eq!(f.engine.agent(id).unwrap().status, Lifecycle::Cancelled);
    }
    assert_eq!(f.answers("chat", "return:a").as_deref(), Some("pending:a"));
    assert_eq!(f.answers(&a, "return:b").as_deref(), Some("pending:b"));
    assert_eq!(
        f.texts("chat")
            .into_iter()
            .find(|(id, _)| id == "return:a")
            .unwrap()
            .1,
        "Sub-agent lead (a) ended: cancelled."
    );
    assert_eq!(f.engine.agent(&other).unwrap().status, Lifecycle::Pending);
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Runnable);
    assert_eq!(f.turn(&a).ended, Ended::Cancelled);
    assert_eq!(f.script.count(), 0, "a cancelled agent makes no request");
    assert!(
        f.engine.cancel_tree(&a).unwrap().is_empty(),
        "cancelling again changes nothing"
    );
}

#[test]
fn agents_message_each_other_within_their_declared_routes() {
    let f = fixture(memory());
    f.chat("chat");
    let mut a = one_shot("left", 0);
    a.message_targets = vec!["b".into(), "c".into()];
    let mut b = one_shot("right", 0);
    b.message_targets = vec!["a".into()];
    let a = spawn(&f, "chat", "a", a).unwrap();
    let b = spawn(&f, "chat", "b", b).unwrap();
    let lead = spawn(&f, "chat", "lead", one_shot("lead", 0)).unwrap();
    let mut c = one_shot("far", 0);
    c.message_targets = vec!["a".into()];
    spawn(&f, &lead, "c", c).unwrap();

    let message = |text: &str| AgentMessage {
        text: text.into(),
        payload: json!({"rows": 3}),
        key: None,
    };
    let id = f
        .engine
        .message_agent(&a, None, message("Found 3 rows."))
        .unwrap();
    assert!(id.starts_with("agent-message:"));
    assert_eq!(
        f.engine
            .message_agent(&a, Some(&b), message("Found 3 rows."))
            .unwrap(),
        id,
        "the same message again is the same message"
    );
    let delivered = f
        .engine
        .messages(&b, Default::default())
        .unwrap()
        .into_iter()
        .filter(|stored| stored.id() == id)
        .collect::<Vec<_>>();
    assert_eq!(delivered.len(), 1);
    assert_eq!(
        (delivered[0].source.as_str(), delivered[0].actor.as_deref()),
        ("agent_message", Some("a"))
    );
    assert!(delivered[0].wake);
    assert_eq!(f.result(&b, &id)["payload"], json!({"rows": 3}));

    let refused =
        |from: &str, to: Option<&str>| match f.engine.message_agent(from, to, message("Hi.")) {
            Err(Error::Invalid(reason)) => reason,
            other => panic!("{other:?}"),
        };
    assert_eq!(
        refused(&a, Some(&lead)),
        "the recipient is outside the sender's message routes"
    );
    assert_eq!(
        refused(&a, Some("c")),
        "the recipient is outside the sender's phase attempt"
    );
    assert_eq!(
        refused(&lead, None),
        "agent messaging requires declared recipients"
    );
    // A participant talks only within its owner's group.
    let mut participant = one_shot("participant", 0);
    participant.owner = Some("a".into());
    participant.message_targets = vec!["a".into(), "b".into()];
    let participant = spawn(&f, "chat", "p", participant).unwrap();
    f.engine
        .message_agent(&participant, None, message("For the owner."))
        .unwrap();
    assert_eq!(
        refused(&participant, Some(&b)),
        "the recipient is outside the sender's phase attempt"
    );

    // Through the tool, from the recipient's own turn.
    f.script.reply(
        "r1",
        "Replying.",
        &[("c1", "message", r#"{"text": "Thanks."}"#)],
    );
    f.script.reply("r2", "Sent.", &[]);
    f.turn(&b);
    let sent = f.result(&b, "result:c1");
    let reply_id = sent["messageId"].as_str().unwrap();
    assert!(
        f.texts(&a)
            .iter()
            .any(|(id, text)| id == reply_id && text == "Thanks.")
    );
}

#[test]
fn the_tree_view_shows_every_agent_and_run_with_its_spec_and_status() {
    let f = fixture(memory());
    f.chat("chat");
    use syzygy_runtime_engine::configuration::{
        HarnessPick, ModelConfig, ModelSetting, ProviderPick, ToolSelection,
    };
    let mut lead = Agent::task("lead", InputKind::Conversation);
    lead.application_tools = ToolSelection::new(["echo".into()]).into();
    lead.delegation_budget = 5.into();
    lead.model = ModelSetting::Fixed {
        model: "deep".into(),
        config: ModelConfig {
            provider: ProviderPick::HostPreferred.into(),
            harness: HarnessPick::Plain.into(),
            provider_tools: vec![].into(),
            reasoning: String::new().into(),
            ..Default::default()
        },
    };
    let lead = Agent::bind(Arc::new(lead).default_config());
    let lead = spawn(&f, "chat", "lead", lead).unwrap();
    let helper = spawn(&f, &lead, "helper", one_shot("helper", 2)).unwrap();
    let run = f
        .engine
        .launch("chat", Launch::new("review", json!({"topic": "logs"})))
        .unwrap()
        .id;

    let nodes = f.engine.agents("chat").unwrap();
    let ids: Vec<&str> = nodes.iter().map(|node| node.id()).collect();
    assert_eq!(ids, [lead.as_str(), helper.as_str(), run.as_str()]);
    let node = &nodes[0];
    use syzygy_runtime_engine::Participant;
    let Participant::Agent(agent) = &node.participant else {
        panic!("expected agent")
    };
    assert_eq!(agent.config.spec().name, "lead");
    assert_eq!(agent.config.spec().input, InputKind::Conversation);
    assert_eq!(agent.status, Lifecycle::Pending);
    assert_eq!(node.parent.as_deref(), Some("chat"));
    assert_eq!(agent.returns_to.as_deref(), Some("chat"));
    assert_eq!(agent.config.tool_allowance(), Some(vec!["echo".to_owned()]));
    assert_eq!(agent.config.delegation_budget(), 5);
    assert_eq!(agent.config.model(), "deep");
    assert!(agent.budget_spent > 0);
    assert!(node.accepts_input);
    assert_eq!(node.children, std::slice::from_ref(&helper));
    let Participant::Agent(child) = &nodes[1].participant else {
        panic!("expected child")
    };
    assert_eq!(
        child.config.tool_allowance(),
        Some(vec!["echo".to_owned()]),
        "a child's tools default to its caller's"
    );
    assert!(
        !nodes[1].accepts_input,
        "a one-shot agent waits for its question"
    );
    let Participant::Workflow { id, definition, .. } = &nodes[2].participant else {
        panic!("expected workflow")
    };
    assert_eq!((definition.as_str(), id.as_str()), ("review", run.as_str()));
    assert_eq!(&f.engine.agent(&lead).unwrap(), agent.as_ref());
    assert!(matches!(f.engine.agent("chat"), Err(Error::NotFound(_))));
    assert_eq!(
        f.engine.agents(&lead).unwrap().len(),
        2,
        "a subtree's view starts at its root"
    );
}

#[test]
fn a_host_ends_an_agent_once_and_its_caller_hears_how() {
    let f = fixture(memory());
    let child = researcher(&f);
    let helper = spawn(&f, &child, "helper", one_shot("helper", 0)).unwrap();
    assert!(
        f.engine
            .end_agent(&child, false, json!({"failure": "lost the thread"}))
            .unwrap()
    );
    assert_eq!(f.entry(&child, "status:end")["state"], "failed");
    assert_eq!(
        f.entry(&child, "status:end")["result"]["failure"],
        "lost the thread"
    );
    let back = format!("return:{child}");
    assert_eq!(f.answers("chat", &back), Some(format!("pending:{child}")));
    assert_eq!(f.result("chat", &back)["status"], "failed");
    assert_eq!(
        f.engine.agent(&helper).unwrap().status,
        Lifecycle::Cancelled,
        "its open descendants are cancelled"
    );
    assert!(
        !f.engine.end_agent(&child, true, Value::Null).unwrap(),
        "an agent ends once"
    );
    assert!(matches!(
        f.engine.end_agent("chat", true, Value::Null),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn a_spawn_under_an_ended_agents_id_binds_it_again_for_a_new_term() {
    let f = fixture(memory());
    f.chat("chat");
    spawn(&f, "chat", "helper", one_shot("helper", 0)).unwrap();
    assert!(
        f.engine
            .end_agent("helper", true, json!({"summary": "first"}))
            .unwrap()
    );
    let again = f
        .engine
        .spawn(
            "chat",
            Spawn {
                id: Some("helper".into()),
                spec: one_shot("helper", 0),
                assignment: support::incoming("assignment-2", "Help again.", "parent"),
            },
        )
        .unwrap();
    assert!(again.new);
    assert_eq!(
        f.entry("helper", "spec:2")["config"]["spec"]["name"],
        "helper"
    );
    assert_eq!(f.engine.conversation("helper").unwrap().term, 2);
    assert!(!f.engine.agent("helper").unwrap().status.terminal());
    assert!(
        f.texts("helper")
            .contains(&("assignment-2".into(), "Help again.".into()))
    );
    f.entry("chat", "pending:helper#2");

    assert!(
        f.engine
            .end_agent("helper", false, json!({"failure": "second"}))
            .unwrap()
    );
    assert_eq!(f.entry("helper", "status:end:2")["state"], "failed");
    assert_eq!(
        f.answers("chat", "return:helper#2"),
        Some("pending:helper#2".into()),
        "the caller hears how the new term ended"
    );

    spawn(&f, "chat", "quitter", one_shot("quitter", 0)).unwrap();
    f.engine.cancel_tree("quitter").unwrap();
    assert!(matches!(
        spawn(&f, "chat", "quitter", one_shot("quitter", 0)),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn concurrent_operator_answers_cannot_both_consume_a_single_question() {
    let log = Arc::new(support::InterruptedLog::default());
    let f = fixture(log.clone());
    f.chat("chat");
    let id = spawn(&f, "chat", "analyst", one_shot("analyst", 0)).unwrap();
    f.script.reply(
        "r1",
        "Question",
        &[(
            "c1",
            "ask",
            r#"{"message":"Which dataset?", "reason":"two match"}"#,
        )],
    );
    assert_eq!(f.turn(&id).ended, Ended::NeedsInput);
    let other = f.restarted();
    log.before_append("message", Some("second"), move || {
        other.send("analyst", "first", "June", Value::Null).unwrap();
    });
    let second = support::incoming("second", "July", "operator");
    assert!(matches!(
        f.engine.deliver(&id, second),
        Err(Error::InputRejected(_))
    ));
    assert!(f.ids(&id).iter().any(|id| id == "first"));
    assert!(f.ids(&id).iter().all(|id| id != "second"));
    assert!(!f.engine.tree_entry(&id).unwrap().accepts_input);
    assert!(
        !f.engine
            .send(&id, "first", "June", Value::Null)
            .unwrap()
            .new
    );
    assert!(matches!(
        f.engine.send(&id, "first", "July", Value::Null),
        Err(Error::Conflict(_))
    ));
}

#[test]
fn an_agent_cannot_take_an_answer_authorized_for_its_previous_term() {
    let log = Arc::new(support::InterruptedLog::default());
    let f = fixture(log.clone());
    f.chat("chat");
    let spec = Agent::new("helper", InputKind::Conversation);
    let id = spawn(&f, "chat", "helper", spec.clone()).unwrap();
    let other = f.restarted();
    log.before_append("message", Some("stale"), move || {
        other
            .end_agent("helper", true, json!({"summary":"first"}))
            .unwrap();
        other
            .spawn(
                "chat",
                Spawn {
                    id: Some("helper".into()),
                    spec,
                    assignment: support::incoming("assignment-2", "Start another task.", "parent"),
                },
            )
            .unwrap();
    });
    assert!(matches!(
        f.engine.send(&id, "stale", "Old", Value::Null),
        Err(Error::InputRejected(_))
    ));
    let mut input = support::incoming("also-stale", "Old", "operator");
    input.term = Some(1);
    assert!(matches!(
        f.engine.deliver(&id, input),
        Err(Error::InputRejected(_))
    ));
    assert!(!f.ids(&id).iter().any(|id| id.ends_with("stale")));
    assert!(f.engine.send(&id, "fresh", "New", Value::Null).unwrap().new);
}

#[test]
fn an_old_turn_cannot_claim_work_under_a_replacement_spec() {
    let log = Arc::new(support::InterruptedLog::default());
    let f = fixture(log.clone());
    f.chat("chat");
    let agent = spawn(&f, "chat", "helper", one_shot("helper", 0)).unwrap();
    let other = f.restarted();
    log.before_append("model", None, move || {
        other
            .end_agent("helper", true, json!({"summary":"first"}))
            .unwrap();
        other
            .spawn(
                "chat",
                Spawn {
                    id: Some("helper".into()),
                    spec: one_shot("replacement", 0),
                    assignment: support::incoming("assignment-2", "Start afresh", "parent"),
                },
            )
            .unwrap();
    });
    f.script.reply("only", "Fresh result", &[]);
    assert!(matches!(f.engine.turn(&agent), Err(Error::Lost)));
    assert_eq!(f.script.count(), 0);
    assert_eq!(f.turn(&agent).requests, 1);
}

#[test]
fn a_child_recorded_after_its_parent_was_cancelled_is_cancelled_too() {
    let log = Arc::new(support::InterruptedLog::default());
    let f = fixture(log.clone());
    f.chat("chat");
    f.script.reply(
        "r1",
        "Delegating.",
        &[(
            "c1",
            "spawn",
            r#"{"role": "researcher", "task": "Find it.", "kind": "one_shot"}"#,
        )],
    );
    f.script.reply("r2", "The child worked.", &[]);
    f.engine
        .send("chat", "input-1", "Research it", Value::Null)
        .unwrap();
    let other = f.restarted();
    log.before_append("message", Some("result:c1"), move || {
        assert_eq!(other.cancel_tree("chat").unwrap(), ["chat"]);
    });
    assert_eq!(f.turn("chat").ended, Ended::Cancelled);
    let child = f.handle("chat", "c1");
    assert_eq!(f.engine.agent(&child).unwrap().status, Lifecycle::Cancelled);
    f.turn(&child);
    assert_eq!(f.script.count(), 1, "the child never asks the model");
}

#[test]
fn a_spawned_child_gives_back_its_grant_when_it_ends() {
    let f = fixture(memory());
    f.chat("chat");
    let lead = spawn(&f, "chat", "lead", one_shot("lead", 2)).unwrap();
    let spent = || f.engine.agent(&lead).unwrap().budget_spent;
    for (id, granted) in [("free", 0), ("costly", 2)] {
        spawn(&f, &lead, id, one_shot("helper", granted)).unwrap();
        assert_eq!(spent(), granted);
        f.engine
            .end_agent(id, true, json!({"summary": "done"}))
            .unwrap();
        assert_eq!(spent(), 0);
    }
}

#[test]
fn branching_while_waiting_leaves_the_only_researcher_and_its_return_with_the_original() {
    let f = fixture(memory());
    let child = researcher(&f);
    let through = f.engine.transcript("chat").unwrap().turns[0]
        .end
        .unwrap()
        .position
        + 1;
    let cut = f.engine.checkpoint("chat", through).unwrap();
    f.engine.fork(&cut, "alternate").unwrap();
    assert_eq!(
        f.engine.execution_tree("chat").unwrap(),
        ["chat", child.as_str()]
    );
    assert_eq!(f.engine.execution_tree("alternate").unwrap(), ["alternate"]);
    assert_eq!(f.engine.activity("alternate").unwrap(), Activity::Idle);
    f.engine
        .send("alternate", "new", "Continue separately", Value::Null)
        .unwrap();
    f.script.reply("branch", "My own answer.", &[]);
    assert_eq!(f.turn("alternate").ended, Ended::Idle);
    assert!(
        f.seen()
            .iter()
            .any(|text| text.contains("Pending subagents belong to the source"))
    );
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Waiting);
    assert_eq!(f.engine.activity(&child).unwrap(), Activity::Runnable);
    let before = f.texts("alternate");
    f.script.reply("r3", "The answer is 42.", &[]);
    assert_eq!(f.turn(&child).ended, Ended::Completed);
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Runnable);
    assert_eq!(f.engine.activity("alternate").unwrap(), Activity::Idle);
    assert_eq!(f.texts("alternate"), before);
    assert_eq!(
        f.result("chat", &format!("return:{child}"))["result"]["summary"],
        "The answer is 42."
    );
    f.engine.delete("alternate").unwrap();
    assert!(f.engine.agent(&child).is_ok());
}

#[test]
fn agents_and_workflows_created_on_a_fork_only_inherit_routing_labels() {
    let f = fixture(memory());
    f.chat("source");
    f.engine
        .send("source", "question", "source-only canary", Value::Null)
        .unwrap();
    f.script.reply("reply", "source-only response", &[]);
    f.turn("source");
    let at = f
        .engine
        .checkpoint("source", f.engine.transcript("source").unwrap().position)
        .unwrap();
    f.engine.fork(&at, "branch").unwrap();
    let child = spawn(&f, "branch", "agent", one_shot("helper", 0)).unwrap();
    f.script.reply("worker", "done", &[]);
    f.turn(&child);
    assert!(!f.seen().join(" ").contains("source-only"));
    let run = f
        .engine
        .launch("branch", Launch::new("review", json!({})))
        .unwrap()
        .id;
    for id in [child, run] {
        assert_eq!(
            f.engine.conversation(&id).unwrap().relationship().unwrap(),
            Some(syzygy_runtime_engine::Parent::Owned {
                conversation: "branch".into()
            })
        );
        assert!(f.engine.inherited_events(&id).unwrap().is_empty());
    }
}
