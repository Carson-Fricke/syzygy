//! Workflow runs on the in-memory log: agent, deterministic and terminal
//! phases along named routes, checked completions, unknown-outcome safety
//! after a crash, steering epochs, stop and start, cancel and failure,
//! phase participants, recovery by folding the ledger again, definition
//! checks, and workers driving a run to the end.

mod control;
mod support;

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    time::Duration,
};

use control::{Fixture, fixture, review};
use serde_json::{Value, json};
use support::{InterruptedLog, Step, lock, reply};
use syzygy_runtime_engine::{
    Action, ActivePhase, Activity, Agent, AgentMessage, Binding, CompletionMode, Control,
    Definition, Ended, Error, InputKind, Kind, Launch, Lifecycle, Phase, PhaseKind, RunState,
    Steering, TurnOutcome, Turned, Window, Worker, WorkerOptions, kinds,
    read::{Fact, PhaseEvent, PhaseStep},
};
use syzygy_runtime_storage::{Log, MemoryLog, NewEntry, Write};

fn memory() -> Arc<dyn Log> {
    Arc::new(MemoryLog::default())
}

#[test]
fn launch_arguments_keep_each_workflow_paired_with_its_own_input() {
    use syzygy_runtime_engine::LaunchTool;
    use syzygy_tool_dispatch::ArgumentSchema;

    let f = fixture(memory());
    let definition = |name: &str, required: &str| {
        let mut d = review(f.extension.clone(), "1");
        d.id = name.into();
        d.input = json!({"type": "object", "required": [required]});
        d
    };
    let first = definition("review", "topic");
    let second = definition("test", "suite");
    let schema = |definitions: &[&Definition]| {
        let parameters = LaunchTool::parameters(definitions);
        ArgumentSchema::compile(&parameters).unwrap()
    };
    let single = schema(&[&first]);
    let multiple = schema(&[&first, &second]);
    let review = json!({"workflow":"review","input":{"topic":"architecture"}});
    let test = json!({"workflow":"test","input":{"suite":"unit"}});
    assert!(multiple.violations(&test, "").is_empty());
    assert!(!single.violations(&test, "").is_empty());
    for validator in [single, multiple] {
        assert!(validator.violations(&review, "").is_empty());
        for invalid in [
            json!({"workflow":"review","input":{"suite":"unit"}}),
            json!({"workflow":"other","input":{"topic":"architecture"}}),
            json!({"workflow":"review"}),
            json!({"input":{"topic":"architecture"}}),
            json!({"workflow":"review","input":{"topic":"architecture"},"extra":true}),
        ] {
            assert!(!validator.violations(&invalid, "").is_empty(), "{invalid}");
        }
    }
}

/// The run's root agent for a phase attempt.
fn agent(run: &str, phase: &str, attempt: u64) -> String {
    format!("{run}:{phase}:{attempt}")
}

/// A chat and a review run it launched, with its draft phase entered.
fn drafting(f: &Fixture) -> (String, String) {
    f.chat("chat");
    let run = f
        .engine
        .launch("chat", Launch::new("review", json!({"topic": "logs"})))
        .unwrap()
        .id;
    assert_eq!(f.turn(&run).ended, Ended::Waiting);
    let writer = agent(&run, "draft", 1);
    (run, writer)
}

/// One reply from `agent` that completes its phase.
fn complete(f: &Fixture, agent: &str, call: &str, completion: Value) -> TurnOutcome {
    let arguments = json!({"completion": completion}).to_string();
    let calls = [(call, "phase_complete", arguments.as_str())];
    f.script.then(vec![Step::Complete(reply(
        &format!("reply-{call}"),
        "Completing the phase.",
        &calls,
    ))]);
    f.turn(agent)
}

fn steering(id: &str, text: &str) -> Steering {
    Steering {
        id: id.into(),
        text: text.into(),
        data: Value::Null,
        actor: Some("operator-1".into()),
    }
}

fn failure(f: &Fixture, conversation: &str, call: &str) -> String {
    let result = f.result(conversation, &format!("result:{call}"));
    result["failure"]["message"].as_str().unwrap().to_owned()
}

#[test]
fn a_run_moves_through_agent_deterministic_and_terminal_phases_along_its_routes() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.reply(
        "r1",
        "Starting a review.",
        &[(
            "c1",
            "launch",
            r#"{"workflow": "review", "input": {"topic": "logs"}}"#,
        )],
    );
    f.script.reply("r2", "The review runs.", &[]);
    f.engine
        .send("chat", "input-1", "Review the note", Value::Null)
        .unwrap();
    assert_eq!(f.turn("chat").ended, Ended::Waiting);
    let run = f.handle("chat", "c1");
    let launched = f.result("chat", "result:c1");
    assert_eq!(launched["executionId"], run.as_str());
    assert_eq!(
        launched["pending"],
        json!({"handle": run, "kind": "workflow"})
    );
    assert!(
        f.texts("chat")
            .contains(&("result:c1".into(), "Workflow 'review' started.".into()))
    );
    let conversation = f.engine.conversation(&run).unwrap();
    assert_eq!(
        (conversation.kind, conversation.parent.as_deref()),
        (Kind::Workflow, Some("chat"))
    );
    let view = f.engine.run(&run).unwrap();
    assert_eq!(
        (view.state, view.chat.as_str()),
        (RunState::Running, "chat")
    );
    assert_eq!(
        view.active,
        [ActivePhase {
            phase: "draft".into(),
            attempt: 1,
            agent: None
        }]
    );
    assert_eq!(f.engine.activity(&run).unwrap(), Activity::Runnable);

    // The driver enters the draft phase: its root agent is a child of the run.
    let outcome = f.turn(&run);
    assert_eq!((outcome.ended, outcome.requests), (Ended::Waiting, 0));
    let writer = agent(&run, "draft", 1);
    assert_eq!(
        f.ids(&run),
        [
            "launch".to_owned(),
            "phase:draft:1:entered".into(),
            format!("pending:{writer}")
        ]
    );
    let spec = Agent::assignment(&f.engine.conversation(&writer).unwrap()).unwrap();
    assert_eq!(
        (
            spec.config.spec().name.as_str(),
            spec.config.spec().input,
            spec.config.spec().completion
        ),
        ("writer", InputKind::OneShot, Some(CompletionMode::Explicit))
    );
    assert_eq!(spec.returns_to.as_deref(), Some(run.as_str()));
    assert_eq!(
        spec.workflow,
        Some(Binding {
            run: run.clone(),
            phase: "draft".into(),
            attempt: 1,
            executor: true,
            epoch: 0,
            attempt_id: f.engine.run(&run).unwrap().frontier[0].attempt_id.clone(),
        })
    );
    assert_eq!(
        f.texts(&writer),
        [("assignment".to_owned(), "Draft the note.".to_owned())]
    );
    assert_eq!(f.engine.activity(&run).unwrap(), Activity::Waiting);

    // The writer completes its phase along the route its completion names.
    let outcome = complete(
        &f,
        &writer,
        "c1",
        json!({"target": "check", "text": "first draft"}),
    );
    assert_eq!(outcome.ended, Ended::Completed);
    let done = f.entry(&run, "phase:draft:1:completed");
    assert_eq!(
        (done["route"].clone(), done["executor"].clone()),
        (json!("check"), json!(writer))
    );
    assert_eq!(done["report"], json!({"phase": "draft", "route": "check"}));
    assert_eq!(f.entry(&writer, "status:end")["state"], "completed");
    assert_eq!(
        f.answers(&run, &format!("return:{writer}")),
        Some(format!("pending:{writer}"))
    );
    assert_eq!(f.result(&writer, "result:c1")["route"], "check");

    // The check runs deterministically and sends the draft for revision.
    assert_eq!(f.turn(&run).ended, Ended::Waiting);
    assert_eq!(*lock(&f.extension.executed), ["check"]);
    assert_eq!(f.entry(&run, "phase:check:1:completed")["route"], "revise");
    let editor = agent(&run, "revise", 1);
    assert_eq!(
        f.texts(&editor),
        [(
            "assignment".to_owned(),
            "Revise the draft: needs work.".to_owned()
        )]
    );
    let view = f.engine.run(&run).unwrap();
    assert_eq!(view.active[0].agent.as_deref(), Some(editor.as_str()));
    assert_eq!(view.phase.as_deref(), Some("revise"));

    // The revision passes a second check, and the run finishes.
    let outcome = complete(
        &f,
        &editor,
        "c2",
        json!({"target": "check", "text": "revised draft"}),
    );
    assert_eq!(outcome.ended, Ended::Completed);
    assert_eq!(f.turn(&run).ended, Ended::Completed);
    assert_eq!(*lock(&f.extension.executed), ["check", "check"]);
    let finished = f.entry(&run, "finished");
    assert_eq!(
        (
            finished["outcome"].clone(),
            finished["phase"].clone(),
            finished["source"].clone()
        ),
        (json!("completed"), json!("done"), json!("check"))
    );
    assert_eq!(finished["output"]["verdict"], "fine");
    assert_eq!(f.entry(&run, "status:end")["state"], "completed");
    let back = format!("return:{run}");
    assert_eq!(f.answers("chat", &back), Some(format!("pending:{run}")));
    assert!(f.texts("chat").contains(&(
        back.clone(),
        format!("Workflow review ({run}) ended: completed.")
    )));
    assert_eq!(f.result("chat", &back)["output"]["verdict"], "fine");
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Runnable);
    let view = f.engine.run(&run).unwrap();
    assert_eq!(
        (view.state, view.phase.as_deref()),
        (RunState::Completed, Some("done"))
    );
    assert!(view.active.is_empty());

    // Its events are its ledger entries, each at its cursor.
    let events = f.engine.run_events(&run, None, None).unwrap();
    assert_eq!((events[0].id.as_str(), events[0].position), ("launch", 2));
    assert_eq!(events.last().unwrap().position, view.cursor);
    let page = f
        .engine
        .run_events(&run, Some(events[2].position), Some(2))
        .unwrap();
    assert_eq!(page, events[3..5]);
    assert_eq!(f.turn(&run).ended, Ended::Completed, "a finished run rests");
}

#[test]
fn phase_completions_are_checked_before_they_are_accepted() {
    let f = fixture(memory());
    let (run, writer) = drafting(&f);
    f.script.then(vec![Step::Complete(reply(
        "r1",
        "Trying.",
        &[
            (
                "c1",
                "phase_complete",
                r#"{"completion": {"target": "nowhere", "text": "x"}}"#,
            ),
            (
                "c2",
                "phase_complete",
                r#"{"completion": {"target": "check"}}"#,
            ),
            (
                "c3",
                "phase_complete",
                r#"{"completion": {"target": "check", "text": "bad"}}"#,
            ),
            ("c4", "complete", r#"{"completion": {"answer": 1}}"#),
            ("c5", "phase_complete", r#"{"completion": {}}"#),
        ],
    ))]);
    f.script.then(vec![Step::Complete(reply(
        "r2",
        "Again.",
        &[(
            "c6",
            "phase_complete",
            r#"{"completion": {"text": "good", "target": "check"}}"#,
        )],
    ))]);
    let outcome = f.turn(&writer);
    assert_eq!((outcome.ended, outcome.requests), (Ended::Completed, 2));
    assert_eq!(
        failure(&f, &writer, "c1"),
        r#"phase "draft" cannot move to "nowhere"; allowed: check"#
    );
    assert_eq!(
        failure(&f, &writer, "c2"),
        "completion is missing required field(s): text"
    );
    assert_eq!(failure(&f, &writer, "c3"), "the draft is not acceptable");
    assert_eq!(
        failure(&f, &writer, "c4"),
        "phase executors must request phase completion"
    );
    assert_eq!(
        failure(&f, &writer, "c5"),
        "completion must be a non-empty JSON object"
    );
    assert_eq!(
        f.entry(&run, "phase:draft:1:completed")["completion"],
        json!({"text": "good", "target": "check"})
    );

    // Only a phase's root agent completes it.
    f.script.reply(
        "r3",
        "Me too.",
        &[(
            "c7",
            "phase_complete",
            r#"{"completion": {"text": "x", "target": "check"}}"#,
        )],
    );
    f.script.reply("r4", "Done.", &[]);
    f.engine
        .send("chat", "input-1", "Complete it", Value::Null)
        .unwrap();
    f.turn("chat");
    assert_eq!(
        failure(&f, "chat", "c7"),
        "phase completion requires the phase's root agent"
    );
}

#[test]
fn a_deterministic_phase_cut_off_by_a_crash_blocks_and_never_runs_again() {
    let f = fixture(memory());
    let (run, writer) = drafting(&f);
    complete(
        &f,
        &writer,
        "c1",
        json!({"target": "check", "text": "first draft"}),
    );
    *lock(&f.extension.crash) = true;
    assert!(catch_unwind(AssertUnwindSafe(|| f.engine.turn(&run))).is_err());
    let ids = f.ids(&run);
    assert!(ids.contains(&"phase:check:1:invoked".to_owned()));
    assert!(!ids.contains(&"phase:check:1:completed".to_owned()));

    // A restarted process folds the ledger again and blocks.
    let engine = f.restarted();
    let Turned::Ran(outcome) = engine.turn(&run).unwrap() else {
        panic!("the run was busy");
    };
    assert_eq!(outcome.ended, Ended::Blocked);
    assert_eq!(*lock(&f.extension.executed), ["check"], "never run again");
    assert_eq!(engine.run(&run).unwrap().state, RunState::Blocked);
    assert_eq!(engine.activity(&run).unwrap(), Activity::Blocked);
    let blocked = f.ids(&run);
    let reason = f.entry(&run, blocked.last().unwrap())["reason"].clone();
    assert_eq!(
        reason,
        r#"phase "check" attempt 1 was invoked but its outcome is unknown; it is never run again"#
    );
    assert_eq!(f.turn(&run).ended, Ended::Blocked);
    assert_eq!(f.ids(&run), blocked, "a block is recorded once");

    // A replay-safe phase runs again instead.
    let f = fixture(memory());
    let mut safe = review(Arc::clone(&f.extension), "1");
    safe.phases[1] = Phase::deterministic("check").replay_safe();
    f.register(safe);
    let (run, writer) = drafting(&f);
    complete(
        &f,
        &writer,
        "c1",
        json!({"target": "check", "text": "revised draft"}),
    );
    *lock(&f.extension.crash) = true;
    assert!(catch_unwind(AssertUnwindSafe(|| f.engine.turn(&run))).is_err());
    let Turned::Ran(outcome) = f.restarted().turn(&run).unwrap() else {
        panic!("the run was busy");
    };
    assert_eq!(outcome.ended, Ended::Completed);
    assert_eq!(*lock(&f.extension.executed), ["check", "check"]);
    assert_eq!(f.engine.run(&run).unwrap().state, RunState::Completed);
}

#[test]
fn a_phase_agents_question_reaches_its_runs_ledger() {
    let f = fixture(memory());
    let (run, writer) = drafting(&f);
    f.script.then(vec![Step::Complete(reply(
        "r1",
        "Asking first.",
        &[(
            "c1",
            "ask",
            r#"{"message": "Which logs?", "reason": "scope"}"#,
        )],
    ))]);
    assert_eq!(f.turn(&writer).ended, Ended::NeedsInput);
    let asked: Vec<_> = f
        .engine
        .events(&run, Window::default())
        .unwrap()
        .into_iter()
        .filter_map(|event| match event.fact {
            Fact::Phase(PhaseEvent {
                phase,
                step:
                    PhaseStep::Asked {
                        agent,
                        executor,
                        question,
                        reason,
                    },
                ..
            }) => Some((phase, agent, executor, question, reason)),
            _ => None,
        })
        .collect();
    assert_eq!(
        asked,
        [(
            "draft".to_owned(),
            writer.clone(),
            true,
            "Which logs?".to_owned(),
            Some("scope".to_owned())
        )]
    );
    // The run keeps waiting on the same attempt.
    let view = f.engine.run(&run).unwrap();
    let active: Vec<&str> = view
        .active
        .iter()
        .map(|phase| phase.phase.as_str())
        .collect();
    assert_eq!(active, ["draft"]);
    let before = f.engine.workflow_graph(&run, None).unwrap();
    assert_eq!(
        before.state("draft"),
        syzygy_runtime_engine::PhaseState::NeedsInput
    );
    f.engine
        .send(&writer, "answer", "Server logs", Value::Null)
        .unwrap();
    let answered = f.restarted().workflow_graph(&run, None).unwrap();
    assert_eq!(answered.questions[0].answer.as_deref(), Some("Server logs"));
    let then = f
        .engine
        .workflow_graph(&run, Some(before.run.cursor))
        .unwrap();
    assert!(!then.questions[0].closed);
    assert!(then.questions[0].answer.is_none());
}

#[test]
fn steering_moves_the_epoch_and_reaches_the_active_phase_agents() {
    let f = fixture(memory());
    let (run, writer) = drafting(&f);
    // In one batch: a job is submitted, the operator steers, and then a
    // completion derived before the steering is stale.
    f.script.then(vec![Step::Complete(reply(
        "r1",
        "Working.",
        &[
            ("c1", "submit", "{}"),
            ("c2", "steer", "{}"),
            (
                "c3",
                "phase_complete",
                r#"{"completion": {"target": "check", "text": "old plan"}}"#,
            ),
        ],
    ))]);
    f.script.then(vec![Step::Complete(reply(
        "r2",
        "Rederived.",
        &[(
            "c4",
            "phase_complete",
            r#"{"completion": {"target": "check", "text": "new plan"}}"#,
        )],
    ))]);
    let outcome = f.turn(&writer);
    assert_eq!((outcome.ended, outcome.requests), (Ended::Completed, 2));
    assert_eq!(
        f.texts(&writer)
            .into_iter()
            .find(|(id, _)| id == "result:c2")
            .unwrap()
            .1,
        "Steered to epoch 1."
    );
    assert_eq!(
        failure(&f, &writer, "c3"),
        "completion is stamped with intent epoch 0 but the execution is at epoch 1; re-derive the contract"
    );
    let copy = format!("steer:{run}:1");
    let messages = f.engine.messages(&writer, Default::default()).unwrap();
    let steered = messages.iter().find(|stored| stored.id() == copy).unwrap();
    assert_eq!(
        (
            steered.message.content().text(),
            steered.source.as_str(),
            steered.actor.as_deref()
        ),
        ("Focus on the error paths.", "operator", Some("operator-1"))
    );
    assert!(
        f.seen()
            .iter()
            .any(|text| text.contains("Focus on the error paths.")),
        "the model rederived with the steering in view"
    );
    let done = f.entry(&run, "phase:draft:1:completed");
    assert_eq!(
        (done["epoch"].clone(), done["completion"]["text"].clone()),
        (json!(1), json!("new plan"))
    );
    assert_eq!(
        f.entry(&run, "control:steer:1")["detail"]["agents"],
        json!([writer])
    );
    let view = f.engine.run(&run).unwrap();
    assert_eq!(
        (view.epoch, view.steering.as_slice()),
        (1, ["steer-1".to_owned()].as_slice())
    );
    assert_eq!(view.jobs, ["job-c1"], "steering cancels no submitted job");
    assert_eq!(
        f.engine
            .steer_workflow(&run, steering("steer-1", "Focus on the error paths."))
            .unwrap(),
        1,
        "the same steering again joins the first"
    );
    assert_eq!(f.engine.run(&run).unwrap().epoch, 1);

    // Agents entered after a steering start at its epoch.
    assert_eq!(f.turn(&run).ended, Ended::Waiting);
    let editor = agent(&run, "revise", 1);
    let spec = Agent::assignment(&f.engine.conversation(&editor).unwrap()).unwrap();
    assert_eq!(spec.workflow.unwrap().epoch, 1);
    assert_eq!(
        f.engine
            .steer_workflow(&run, steering("steer-2", "Shorter, please."))
            .unwrap(),
        2
    );
    assert!(f.ids(&editor).contains(&format!("steer:{run}:2")));
    assert!(
        !f.ids(&writer).contains(&format!("steer:{run}:2")),
        "an agent whose phase completed is not steered"
    );
    assert_eq!(f.engine.activity(&editor).unwrap(), Activity::Runnable);
}

#[test]
fn steering_between_phases_reaches_the_next_agent_once() {
    let f = fixture(memory());
    let (run, writer) = drafting(&f);
    let done = complete(
        &f,
        &writer,
        "c1",
        json!({"target": "check", "text": "draft"}),
    );
    assert_eq!(done.ended, Ended::Completed);
    for _ in 0..2 {
        assert_eq!(
            f.engine
                .steer_workflow(&run, steering("next", "Check storage."))
                .unwrap(),
            1
        );
    }
    assert_eq!(f.turn(&run).ended, Ended::Waiting);
    let editor = agent(&run, "revise", 1);
    let copies: Vec<_> = f
        .texts(&editor)
        .into_iter()
        .filter(|(_, text)| text == "Check storage.")
        .collect();
    assert_eq!(
        copies,
        [(format!("steer:{run}:1"), String::from("Check storage."))]
    );
}

#[test]
fn a_mismatched_definition_blocks_the_whole_active_group() {
    let f = fixture(memory());
    *lock(&f.extension.critic) = true;
    let (_, writer) = drafting(&f);
    f.register(review(Arc::clone(&f.extension), "2"));
    for agent in [format!("{writer}:critic"), writer] {
        assert_eq!(f.engine.activity(&agent).unwrap(), Activity::Blocked);
        assert_eq!(f.turn(&agent).ended, Ended::Blocked);
        assert!(
            matches!(f.engine.turn_now(&agent).unwrap(), Turned::Ran(result) if result.ended == Ended::Blocked)
        );
    }
}

#[test]
fn the_whole_phase_group_must_fit_before_any_agent_is_admitted() {
    let f = control::fixture_with(memory(), |settings| settings.max_children = 1);
    *lock(&f.extension.critic) = true;
    f.chat("chat");
    let run = f
        .engine
        .launch("chat", Launch::new("review", json!({"topic": "logs"})))
        .unwrap()
        .id;
    f.turn(&run);
    assert_eq!(f.engine.run(&run).unwrap().state, RunState::Failed);
    assert_eq!(f.engine.tree(&run).unwrap(), [run]);
}

#[test]
fn a_stopped_run_enters_no_new_phase_until_it_starts_again() {
    let f = fixture(memory());
    let (run, writer) = drafting(&f);
    f.engine.stop_workflow(&run).unwrap();
    assert_eq!(f.engine.run(&run).unwrap().state, RunState::Stopped);
    // The phase already entered goes on.
    complete(
        &f,
        &writer,
        "c1",
        json!({"target": "check", "text": "first draft"}),
    );
    assert_eq!(f.turn(&run).ended, Ended::Stopped);
    assert!(lock(&f.extension.executed).is_empty());
    assert_eq!(f.engine.activity(&run).unwrap(), Activity::Idle);
    f.engine.start_workflow(&run).unwrap();
    assert_eq!(f.engine.run(&run).unwrap().state, RunState::Running);
    assert_eq!(f.turn(&run).ended, Ended::Waiting);
    assert_eq!(*lock(&f.extension.executed), ["check"]);

    // A run launched without starting waits for its start.
    let mut launch = Launch::new("review", json!({}));
    launch.start = false;
    let queued = f.engine.launch("chat", launch).unwrap().id;
    assert_eq!(f.engine.run(&queued).unwrap().state, RunState::Queued);
    assert_eq!(f.turn(&queued).ended, Ended::Idle);
    assert_eq!(f.ids(&queued), ["launch"]);
    f.engine.start_workflow(&queued).unwrap();
    assert_eq!(f.turn(&queued).ended, Ended::Waiting);
    assert_eq!(f.engine.run(&queued).unwrap().active[0].attempt, 1);
}

#[test]
fn cancelling_a_run_cancels_its_agents_and_a_phase_agent_that_ends_unfinished_fails_it() {
    let f = fixture(memory());
    let (run, writer) = drafting(&f);
    assert_eq!(
        f.engine.cancel_tree(&run).unwrap(),
        [run.clone(), writer.clone()]
    );
    assert_eq!(f.engine.run(&run).unwrap().state, RunState::Cancelled);
    assert_eq!(
        f.engine.agent(&writer).unwrap().status,
        Lifecycle::Cancelled
    );
    let back = format!("return:{run}");
    assert_eq!(f.answers("chat", &back), Some(format!("pending:{run}")));
    assert_eq!(f.result("chat", &back)["status"], "cancelled");
    assert_eq!(
        f.answers(&run, &format!("return:{writer}")),
        Some(format!("pending:{writer}"))
    );
    assert_eq!(f.turn(&run).ended, Ended::Cancelled);
    assert_eq!(f.engine.activity(&run).unwrap(), Activity::Cancelled);
    assert!(matches!(
        f.engine
            .steer_workflow(&run, steering("steer-1", "Too late.")),
        Err(Error::Invalid(_))
    ));

    // A phase agent that ends without completing its phase fails the run.
    let run = f
        .engine
        .launch("chat", Launch::new("review", json!({})))
        .unwrap()
        .id;
    f.turn(&run);
    f.engine.cancel_tree(&agent(&run, "draft", 1)).unwrap();
    assert_eq!(f.engine.activity(&run).unwrap(), Activity::Runnable);
    assert_eq!(f.turn(&run).ended, Ended::Completed);
    let finished = f.entry(&run, "finished");
    assert_eq!(finished["outcome"], "failed");
    assert!(
        finished["reason"]
            .as_str()
            .unwrap()
            .starts_with(r#"phase "draft" attempt 1 ended without a completion"#)
    );
    assert_eq!(f.engine.run(&run).unwrap().state, RunState::Failed);
    assert_eq!(
        f.result("chat", &format!("return:{run}"))["status"],
        "failed"
    );

    // The host can fail a run itself.
    let run = f
        .engine
        .launch("chat", Launch::new("review", json!({})))
        .unwrap()
        .id;
    f.turn(&run);
    f.engine
        .fail_workflow(&run, "the operator gave up")
        .unwrap();
    f.engine.fail_workflow(&run, "again").unwrap();
    assert_eq!(f.entry(&run, "finished")["reason"], "the operator gave up");
    assert_eq!(f.engine.run(&run).unwrap().state, RunState::Failed);
    assert_eq!(
        f.engine.agent(&agent(&run, "draft", 1)).unwrap().status,
        Lifecycle::Cancelled,
        "a finished run closes its open agents"
    );

    // A run that ended with an agent still open, as a crash between its end
    // and that cleanup leaves it, closes the agent on its next turn.
    let run = f
        .engine
        .launch("chat", Launch::new("review", json!({})))
        .unwrap()
        .id;
    f.turn(&run);
    let end =
        NewEntry::new("status:end", "status", json!({"state": "failed"})).with("state", "failed");
    let write = Write {
        conversation: &run,
        after: None,
        entries: &[end],
    };
    f.log.append("tests", &[write]).unwrap();
    assert_eq!(f.engine.activity(&run).unwrap(), Activity::Runnable);
    assert_eq!(f.turn(&run).ended, Ended::Completed);
    assert_eq!(
        f.engine.agent(&agent(&run, "draft", 1)).unwrap().status,
        Lifecycle::Cancelled
    );
    assert_eq!(f.engine.activity(&run).unwrap(), Activity::Cancelled);
}

#[test]
fn phase_participants_work_beside_the_root_agent_until_its_attempt_completes() {
    let f = fixture(memory());
    *lock(&f.extension.critic) = true;
    let (run, writer) = drafting(&f);
    let critic = format!("{writer}:critic");
    let entered = f.entry(&run, "phase:draft:1:entered");
    assert_eq!(entered["participants"], json!([critic]));
    assert!(f.ids(&run).contains(&format!("pending:{critic}")));
    let spec = Agent::assignment(&f.engine.conversation(&critic).unwrap()).unwrap();
    assert_eq!(spec.owner.as_deref(), Some(writer.as_str()));
    assert_eq!(spec.returns_to.as_deref(), Some(run.as_str()));
    assert_eq!(
        spec.workflow,
        Some(Binding {
            run: run.clone(),
            phase: "draft".into(),
            attempt: 1,
            executor: false,
            epoch: 0,
            attempt_id: f.engine.run(&run).unwrap().frontier[0].attempt_id.clone(),
        })
    );
    let node = f.engine.agent(&critic).unwrap();
    assert_eq!(
        (
            node.workflow.as_ref().map(|binding| binding.phase.as_str()),
            node.workflow.as_ref().unwrap().executor
        ),
        (Some("draft"), false)
    );
    let note = |text: &str| AgentMessage {
        text: text.into(),
        payload: Value::Null,
        key: None,
    };
    let id = f
        .engine
        .message_agent(&critic, None, note("Too long."))
        .unwrap();
    let graph = f.engine.workflow_graph(&run, None).unwrap();
    assert_eq!(graph.messages.len(), 1);
    assert_eq!(graph.messages[0].message, id);
    assert_eq!(graph.agents[1].owner.as_deref(), Some(writer.as_str()));
    assert!(graph.subscriptions.is_empty());
    assert!(
        f.texts(&writer)
            .iter()
            .any(|(message, text)| *message == id && text == "Too long.")
    );

    f.engine
        .steer_workflow(&run, steering("steer-1", "Be brief."))
        .unwrap();
    for agent in [&writer, &critic] {
        assert!(f.ids(agent).contains(&format!("steer:{run}:1")));
    }
    f.engine
        .message_agent(&critic, None, note("Still too long."))
        .unwrap();

    let outcome = complete(
        &f,
        &writer,
        "c1",
        json!({"target": "check", "text": "short"}),
    );
    assert_eq!(outcome.ended, Ended::Completed);
    assert!(matches!(
        f.engine.message_agent(&critic, None, note("Wait!")),
        Err(Error::Invalid(reason)) if reason == "the target phase attempt has ended"
    ));
    assert_eq!(f.turn(&run).ended, Ended::Waiting);
    assert_eq!(
        f.engine.agent(&critic).unwrap().status,
        Lifecycle::Cancelled,
        "a completed attempt closes its participants"
    );
}

fn complete_before_claim(log: &InterruptedLog, f: &Fixture, writer: String, kind: &'static str) {
    let engine = f.restarted();
    log.before_append(kind, None, move || {
        engine
            .complete_phase(
                &writer,
                &json!({"target": "check", "text": "draft"}),
                None,
                None,
            )
            .unwrap()
            .unwrap();
    });
}

#[test]
fn a_phase_completion_preempts_a_participants_model_claim_before_cleanup() {
    let log = Arc::new(InterruptedLog::default());
    let f = fixture(log.clone());
    *lock(&f.extension.critic) = true;
    let (run, writer) = drafting(&f);
    let critic = format!("{writer}:critic");
    let before = f.ids(&critic);
    assert_eq!(f.engine.activity(&critic).unwrap(), Activity::Runnable);
    complete_before_claim(&log, &f, writer, kinds::MODEL);
    f.script.reply("extra", "This must not run.", &[]);
    let outcome = f.turn(&critic);
    assert_eq!((outcome.ended, outcome.requests), (Ended::Cancelled, 0));
    assert!(f.ids(&run).contains(&"phase:draft:1:completed".to_owned()));
    // The driver's cleanup has not touched the participant yet. Neither a
    // worker nor a host forcing another turn may dispatch the old assignment.
    assert_eq!(f.engine.activity(&critic).unwrap(), Activity::Cancelled);
    assert_eq!(f.turn(&critic).ended, Ended::Cancelled);
    assert!(matches!(
        f.engine.turn_now(&critic).unwrap(),
        Turned::Ran(result) if result.ended == Ended::Cancelled
    ));
    assert_eq!(f.ids(&critic), before);
    assert_eq!(f.script.count(), 0);
    assert_eq!(f.turn(&run).ended, Ended::Waiting);
    assert_eq!(
        f.engine.agent(&critic).unwrap().status,
        Lifecycle::Cancelled
    );
}

#[test]
fn a_phase_completion_skips_a_participants_unclaimed_tool_batch() {
    let log = Arc::new(InterruptedLog::default());
    let f = fixture(log.clone());
    *lock(&f.extension.critic) = true;
    let (run, writer) = drafting(&f);
    let critic = format!("{writer}:critic");
    complete_before_claim(&log, &f, writer, kinds::CALL);
    f.script.reply(
        "work",
        "",
        &[("c1", "submit", "{}"), ("c2", "submit", "{}")],
    );
    let outcome = f.turn(&critic);
    assert_eq!((outcome.ended, outcome.calls), (Ended::Cancelled, 0));
    assert!(f.engine.run(&run).unwrap().jobs.is_empty());
    for id in ["result:c1", "result:c2"] {
        assert_eq!(f.result(&critic, id)["failure"]["kind"], "cancelled");
    }
    assert_eq!(f.engine.activity(&critic).unwrap(), Activity::Cancelled);
}

#[test]
fn a_helper_cannot_start_after_the_executor_ends_even_when_the_run_has_not_moved() {
    let log = Arc::new(InterruptedLog::default());
    let f = fixture(log.clone());
    *lock(&f.extension.critic) = true;
    let (run, writer) = drafting(&f);
    let critic = format!("{writer}:critic");
    f.script.reply(
        "delegate",
        "",
        &[(
            "c1",
            "spawn",
            r#"{"role":"reader","task":"Read the note."}"#,
        )],
    );
    f.script.reply("waiting", "Waiting for the reader.", &[]);
    assert_eq!(f.turn(&critic).ended, Ended::Waiting);
    let helper = f.handle(&critic, "c1");
    assert_eq!(f.engine.activity(&helper).unwrap(), Activity::Runnable);
    let engine = f.restarted();
    let before = f.ids(&run);
    log.before_append(kinds::MODEL, None, move || {
        engine
            .control(&writer, Control::new(Action::Cancel))
            .unwrap()
    });
    f.script.reply("extra", "This must not run.", &[]);
    let outcome = f.turn(&helper);
    assert_eq!((outcome.ended, outcome.requests), (Ended::Cancelled, 0));
    assert_eq!(f.ids(&run), before);
    assert_eq!(f.script.unplayed(), 1);
    assert_eq!(f.engine.activity(&helper).unwrap(), Activity::Cancelled);
}

#[test]
fn a_changed_but_still_open_attempt_refreshes_its_claim_once() {
    let log = Arc::new(InterruptedLog::default());
    let f = fixture(log.clone());
    *lock(&f.extension.critic) = true;
    let (run, writer) = drafting(&f);
    let engine = f.restarted();
    // Stop only prevents entering the next phase.
    log.before_append(kinds::MODEL, None, move || {
        engine.stop_workflow(&run).unwrap()
    });
    f.script.reply("critique", "Looks good.", &[]);
    let outcome = f.turn(&format!("{writer}:critic"));
    assert_eq!(outcome.requests, 1);
    assert_eq!(f.script.count(), 1);
}

#[test]
fn a_restarted_driver_picks_up_from_the_ledger_alone() {
    let f = fixture(memory());
    f.chat("chat");
    let run = f
        .engine
        .launch("chat", Launch::new("review", json!({})))
        .unwrap()
        .id;
    *lock(&f.extension.seed_crash) = true;
    assert!(catch_unwind(AssertUnwindSafe(|| f.engine.turn(&run))).is_err());
    assert_eq!(f.ids(&run), ["launch"], "nothing landed before the crash");

    let engine = f.restarted();
    let Turned::Ran(outcome) = engine.turn(&run).unwrap() else {
        panic!("the run was busy");
    };
    assert_eq!(outcome.ended, Ended::Waiting);
    assert_eq!(*lock(&f.extension.seeded), ["draft"]);
    let writer = agent(&run, "draft", 1);
    assert_eq!(
        engine.run(&run).unwrap(),
        f.engine.run(&run).unwrap(),
        "every engine reads the same run"
    );
    complete(
        &f,
        &writer,
        "c1",
        json!({"target": "check", "text": "revised draft"}),
    );
    let Turned::Ran(outcome) = f.restarted().turn(&run).unwrap() else {
        panic!("the run was busy");
    };
    assert_eq!(outcome.ended, Ended::Completed);
    assert_eq!(f.engine.run(&run).unwrap().state, RunState::Completed);
}

#[test]
fn definitions_are_validated_and_runs_keep_the_version_they_launched_under() {
    let f = fixture(memory());
    let extension = Arc::clone(&f.extension);
    let base = || review(Arc::clone(&extension), "1");
    let invalid = |definition: Definition| match definition.validate() {
        Err(Error::Invalid(message)) => message,
        other => panic!("{other:?}"),
    };
    assert!(base().validate().is_ok());
    let mut orphan = base();
    orphan.phases.push(Phase::deterministic("orphan"));
    assert!(
        invalid(orphan.route("orphan", "done", &["done"]))
            .contains(r#"node "orphan" has unconnected inputs"#)
    );
    assert!(
        invalid(base().route("draft", "skip", &["nowhere"])).contains("undeclared destination")
    );
    assert!(
        invalid(base().route("done", "again", &["draft"]))
            .contains("only terminal nodes have no routes")
    );
    let mut twice = base();
    twice.phases.push(Phase::deterministic("check"));
    assert!(invalid(twice).contains("declared twice"));
    let mut defaulted = base();
    defaulted.phases[0] = defaulted.phases[0].clone().with_route("nowhere");
    assert!(invalid(defaulted).contains("which is not one of its routes"));
    let endless = Definition::new("loop", "1", "a", vec![Phase::deterministic("a")]).route(
        "a",
        "again",
        &["a"],
    );
    assert!(invalid(endless).contains("at least one terminal phase"));

    f.chat("chat");
    assert!(matches!(
        f.engine.launch("chat", Launch::new("nope", json!({}))),
        Err(Error::Invalid(message)) if message == "unknown workflow: nope"
    ));
    assert!(matches!(
        f.engine.launch("chat", Launch::new("review", json!([1]))),
        Err(Error::Invalid(_))
    ));
    let mut elsewhere = Launch::new("review", json!({}));
    elsewhere.entry = Some("revise".into());
    assert!(matches!(
        f.engine.launch("chat", elsewhere),
        Err(Error::Invalid(message)) if message.contains("cannot start at phase")
    ));

    // A run is driven only by the version it launched under.
    let run = f
        .engine
        .launch("chat", Launch::new("review", json!({})))
        .unwrap()
        .id;
    f.register(review(Arc::clone(&extension), "2"));
    assert_eq!(f.turn(&run).ended, Ended::Blocked);
    let view = f.engine.run(&run).unwrap();
    assert_eq!(view.state, RunState::Blocked);
    let blocked = f.ids(&run);
    assert!(
        f.entry(&run, blocked.last().unwrap())["reason"]
            .as_str()
            .unwrap()
            .contains("registered at version 2 but the run was launched at version 1")
    );
    assert_eq!(f.turn(&run).ended, Ended::Blocked);
    assert_eq!(f.ids(&run), blocked, "a block is recorded once");
    f.register(review(extension, "1"));
    assert_eq!(f.turn(&run).ended, Ended::Waiting);
    assert_eq!(f.engine.run(&run).unwrap().state, RunState::Running);
}

#[test]
fn workers_drive_a_run_and_its_agents_to_the_end() {
    let f = fixture(memory());
    f.chat("chat");
    let mut worker = Worker::new(f.engine.clone(), WorkerOptions::default()).unwrap();
    f.script.reply(
        "r1",
        "Starting a review.",
        &[(
            "c1",
            "launch",
            r#"{"workflow": "review", "input": {"topic": "logs"}}"#,
        )],
    );
    f.script.reply("r2", "The review runs.", &[]);
    f.script.then(vec![Step::Complete(reply(
        "r3",
        "Drafted.",
        &[(
            "c2",
            "phase_complete",
            r#"{"completion": {"target": "check", "text": "revised draft"}}"#,
        )],
    ))]);
    f.script.reply("r4", "The review is done.", &[]);
    f.engine
        .send("chat", "input-1", "Review the note", Value::Null)
        .unwrap();
    for _ in 0..50 {
        for ran in worker.step(Duration::from_millis(20)).unwrap() {
            ran.result.unwrap();
        }
        if f.script.unplayed() == 0 && f.engine.activity("chat").unwrap() == Activity::Idle {
            break;
        }
    }
    let run = f.handle("chat", "c1");
    assert_eq!(f.engine.run(&run).unwrap().state, RunState::Completed);
    assert_eq!(f.script.count(), 4);
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
    assert!(
        f.seen()
            .iter()
            .any(|text| text.contains(&format!("Workflow review ({run}) ended: completed.")))
    );
}

#[test]
fn a_host_can_finish_a_run_completed_and_steering_keeps_its_data() {
    let f = fixture(memory());
    let (run, writer) = drafting(&f);
    let mut steered = steering("steer-1", "Mind the logs.");
    steered.data = json!({"intent": "refocus"});
    assert_eq!(f.engine.steer_workflow(&run, steered).unwrap(), 1);
    assert_eq!(
        f.entry(&run, "control:steer:1")["detail"]["data"],
        json!({"intent": "refocus"})
    );

    let mut detail = serde_json::Map::new();
    detail.insert("summary".into(), json!("done by hand"));
    f.engine.finish_workflow(&run, true, detail).unwrap();
    let finished = f.entry(&run, "finished");
    assert_eq!(
        (finished["outcome"].clone(), finished["summary"].clone()),
        (json!("completed"), json!("done by hand"))
    );
    assert_eq!(f.engine.run(&run).unwrap().state, RunState::Completed);
    assert_eq!(
        f.engine.agent(&writer).unwrap().status,
        Lifecycle::Cancelled,
        "a finished run closes its open agents"
    );
    let returned = f.result("chat", &format!("return:{run}"));
    assert!(returned.contains_key("workflow"), "{returned:?}");
    f.engine
        .finish_workflow(&run, false, serde_json::Map::new())
        .unwrap();
    assert_eq!(
        f.engine.run(&run).unwrap().state,
        RunState::Completed,
        "a run that ended is left as it is"
    );
}

#[test]
fn a_seed_shapes_the_assignment_and_gives_context_before_it() {
    let f = fixture(memory());
    *lock(&f.extension.context) = true;
    let (_, writer) = drafting(&f);
    assert_eq!(
        f.texts(&writer),
        [
            ("source-1".to_owned(), "The original request.".to_owned()),
            (
                "brief".to_owned(),
                "Draft the note from the source.".to_owned()
            ),
        ]
    );
    let messages = f.engine.messages(&writer, Window::default()).unwrap();
    assert_eq!(
        (messages[0].wake, messages[1].wake),
        (false, true),
        "only the assignment wakes the agent"
    );
    assert_eq!(messages[1].data, json!({"kind": "brief", "attempt": 1}));
    assert_eq!(f.engine.activity(&writer).unwrap(), Activity::Runnable);
}

#[test]
fn a_run_shows_its_frontier_and_a_host_completes_a_phase_as_the_tool_would() {
    let f = fixture(memory());
    let (run, writer) = drafting(&f);
    let view = f.engine.run(&run).unwrap();
    let draft = &view.frontier[0];
    assert_eq!(
        (
            draft.phase.as_str(),
            draft.history.as_slice(),
            draft.source.as_deref(),
            draft.inputs.as_slice(),
            draft.terminal
        ),
        (
            "draft",
            &[][..],
            None,
            &[("input".to_owned(), 0)][..],
            false
        )
    );
    assert!(!draft.attempt_id.is_empty());

    let complete = |agent: &str, completion: Value| {
        f.engine
            .complete_phase(agent, &completion, None, None)
            .unwrap()
    };
    assert_eq!(
        complete("chat", json!({"text": "x"})),
        Err("phase completion requires the phase's root agent".into())
    );
    assert_eq!(
        complete(&writer, json!({})),
        Err("completion must be a non-empty JSON object".into())
    );
    assert_eq!(
        complete(&writer, json!({"target": "check"})),
        Err("completion is missing required field(s): text".into())
    );
    // A host that knows the epoch a completion was derived under names it.
    f.engine
        .steer_workflow(&run, steering("steer-1", "Shorter."))
        .unwrap();
    let stale = f
        .engine
        .complete_phase(
            &writer,
            &json!({"target": "check", "text": "draft"}),
            None,
            Some(0),
        )
        .unwrap();
    assert_eq!(
        stale,
        Err("completion is stamped with intent epoch 0 but the execution is at epoch 1; re-derive the contract".into())
    );
    let accepted = f
        .engine
        .complete_phase(
            &writer,
            &json!({"target": "check", "text": "draft"}),
            None,
            Some(1),
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        (accepted["route"].clone(), accepted["phase"].clone()),
        (json!("check"), json!("draft"))
    );
    assert_eq!(f.entry(&writer, "status:end")["state"], "completed");
    assert_eq!(
        f.answers(&run, &format!("return:{writer}")),
        Some(format!("pending:{writer}"))
    );
    // The same completion again finds the accepted one; another conflicts.
    assert_eq!(
        complete(&writer, json!({"target": "check", "text": "draft"})),
        Ok(accepted)
    );
    assert_eq!(
        complete(&writer, json!({"target": "check", "text": "other"})),
        Err("completion conflicts with the accepted attempt".into())
    );

    // The frontier moves on along the route, carrying the completion.
    let view = f.engine.run(&run).unwrap();
    let check = &view.frontier[0];
    assert_eq!(
        (
            check.phase.as_str(),
            check.history.as_slice(),
            check.source.as_deref(),
            check.inputs.as_slice()
        ),
        (
            "check",
            &[1][..],
            Some("draft"),
            &[("input".to_owned(), 1)][..]
        )
    );
    assert_eq!(f.turn(&run).ended, Ended::Waiting);
    let view = f.engine.run(&run).unwrap();
    assert_eq!(view.frontier[0].phase, "revise");
    assert_eq!(view.frontier[0].history, [1, 2]);
}

#[test]
fn a_revisit_binds_the_phase_agent_again_and_continues_its_conversation() {
    let f = fixture(memory());
    let mut definition = review(Arc::clone(&f.extension), "1");
    for phase in &mut definition.phases {
        if let PhaseKind::Agent(agent) = &mut phase.kind {
            agent.reuse = syzygy_runtime_engine::configuration::ReusePolicy::Continue;
        }
    }
    f.register(definition);
    let (run, writer) = drafting(&f);
    complete(
        &f,
        &writer,
        "c1",
        json!({"target": "check", "text": "first draft"}),
    );
    assert_eq!(f.turn(&run).ended, Ended::Waiting);
    let editor = agent(&run, "revise", 1);
    let outcome = complete(
        &f,
        &editor,
        "c2",
        json!({"target": "check", "text": "second try"}),
    );
    assert_eq!(outcome.ended, Ended::Completed);
    assert_eq!(f.turn(&run).ended, Ended::Waiting);

    // The check sent the draft back: the editor is bound again for the
    // second attempt instead of a new agent being spawned.
    let view = f.engine.run(&run).unwrap();
    assert_eq!(
        (view.active[0].agent.as_deref(), view.active[0].attempt),
        (Some(editor.as_str()), 2)
    );
    assert!(f.engine.conversation(&agent(&run, "revise", 2)).is_err());
    assert_eq!(
        lock(&f.extension.seed_agents).last().cloned().flatten(),
        Some(editor.clone()),
        "the seed is written for the agent the revisit binds"
    );
    let conversation = f.engine.conversation(&editor).unwrap();
    assert_eq!(conversation.term, 2);
    let binding = Agent::assignment(&conversation).unwrap().workflow.unwrap();
    assert_eq!((binding.attempt, binding.executor), (2, true));
    assert_eq!(binding.attempt_id, view.frontier[0].attempt_id);
    assert_eq!(f.engine.agent(&editor).unwrap().status, Lifecycle::Running);
    let texts = f.texts(&editor);
    assert_eq!(texts[0].0, "assignment");
    assert_eq!(
        texts.last().unwrap(),
        &(
            "assignment:2".to_owned(),
            "Revise the draft: needs work.".to_owned()
        ),
        "it continues its conversation with the new assignment"
    );
    assert_eq!(f.engine.activity(&editor).unwrap(), Activity::Runnable);
    assert!(f.ids(&run).contains(&format!("pending:{editor}#2")));

    // Its second term ends once more, and the run goes on to the end.
    let outcome = complete(
        &f,
        &editor,
        "c3",
        json!({"target": "check", "text": "revised draft"}),
    );
    assert_eq!(outcome.ended, Ended::Completed);
    assert_eq!(f.entry(&editor, "status:end:2")["state"], "completed");
    assert_eq!(
        f.answers(&run, &format!("return:{editor}#2")),
        Some(format!("pending:{editor}#2"))
    );
    assert_eq!(f.turn(&run).ended, Ended::Completed);
    assert_eq!(f.engine.run(&run).unwrap().state, RunState::Completed);
}

#[test]
fn a_refused_seed_fails_the_attempts_agent_and_the_run() {
    let f = fixture(memory());
    f.chat("chat");
    *lock(&f.extension.seed_refusal) = Some("the assignment has unsupported characters".into());
    let run = f
        .engine
        .launch("chat", Launch::new("review", json!({"topic": "logs"})))
        .unwrap()
        .id;
    f.turn(&run);
    let view = f.engine.run(&run).unwrap();
    assert_eq!(view.state, RunState::Failed);
    assert_eq!(
        view.outcome.unwrap()["reason"],
        "the assignment has unsupported characters"
    );
    // The attempt's agent shows who could not start it.
    let writer = agent(&run, "draft", 1);
    let node = f.engine.agent(&writer).unwrap();
    assert_eq!(
        (
            node.status,
            node.workflow.as_ref().map(|binding| binding.phase.as_str())
        ),
        (Lifecycle::Failed, Some("draft"))
    );
    assert_eq!(
        f.entry(&writer, "status:end")["result"]["failure"],
        "the assignment has unsupported characters"
    );
    assert_eq!(f.texts(&writer)[0].1, "Draft the note.");
}

#[test]
fn a_phase_agents_interruptions_reach_the_conversation_that_launched_its_run() {
    let f = fixture(memory());
    let (run, writer) = drafting(&f);
    for _ in 0..4 {
        f.script.then(vec![Step::Fail(
            syzygy_runtime_contracts::model::ProviderError::disconnected("connection reset"),
        )]);
    }
    assert!(matches!(f.turn(&writer).ended, Ended::Scheduled(_)));
    let report = format!("report:recovery:{writer}:status:1");
    assert!(
        f.ids("chat").contains(&report),
        "the run never runs a model, so its caller hears of it"
    );
    assert!(!f.ids(&run).contains(&report));
    assert_eq!(
        f.result("chat", &report)["childRecovery"]["sub_agent_id"],
        json!(writer)
    );
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Runnable);
}

#[test]
fn fatal_executor_fault_reaches_the_caller_once_through_the_run() {
    let f = fixture(memory());
    let (run, writer) = drafting(&f);
    let before = f.ids("chat");
    f.script.then(vec![Step::Fail(
        syzygy_runtime_contracts::model::ProviderError::fault("decoder broke"),
    )]);
    assert!(matches!(f.engine.turn(&writer), Err(Error::Host(_))));
    assert_eq!(f.ids("chat"), before);
    assert_eq!(
        f.entry(&writer, "status:1")["failure"]["kind"],
        "runtime_fault"
    );
    f.engine
        .finish_workflow(&run, false, serde_json::Map::new())
        .unwrap();
    let replies = f.engine.messages("chat", Window::default()).unwrap();
    assert_eq!(replies.len(), 1);
    assert!(replies[0].wake);
}

fn phase_input(f: &Fixture, run: &str, id: &str) -> syzygy_runtime_engine::Delivery {
    let mut input = support::incoming(id, "Progress", "delivery");
    input.phase = Some(syzygy_runtime_engine::PhaseTarget {
        chat: "chat".into(),
        run: run.into(),
        attempt_id: f.engine.run(run).unwrap().frontier[0].attempt_id.clone(),
        epoch: 0,
    });
    input
}

#[test]
fn a_phase_completion_fences_external_delivery_and_its_pending_returns() {
    let log = Arc::new(InterruptedLog::default());
    let f = fixture(log.clone());
    *lock(&f.extension.critic) = true;
    let (run, writer) = drafting(&f);
    let critic = format!("{writer}:critic");
    let mut input = phase_input(&f, &run, "late");
    input
        .expected
        .push(syzygy_runtime_engine::read::Awaiting::new("pilot", "job"));
    complete_before_claim(&log, &f, writer, kinds::MESSAGE);
    assert!(matches!(
        f.engine.deliver(&critic, input),
        Err(Error::PhaseExpired(_))
    ));
    let ids = f.ids(&critic);
    assert!(!ids.iter().any(|id| id == "late" || id == "pending:pilot"));
    assert!(!f.engine.tree_entry(&critic).unwrap().accepts_input);
}

#[test]
fn steering_between_scope_check_and_append_invalidates_the_whole_answer() {
    let log = Arc::new(InterruptedLog::default());
    let f = fixture(log.clone());
    let (run, writer) = drafting(&f);
    let mut start = phase_input(&f, &run, "start");
    start
        .expected
        .push(syzygy_runtime_engine::read::Awaiting::new("pilot", "job"));
    assert!(f.engine.deliver(&writer, start.clone()).unwrap().new);
    assert!(!f.engine.deliver(&writer, start).unwrap().new);
    let mut answer = phase_input(&f, &run, "outcome");
    let other = f.restarted();
    let key = run.clone();
    log.before_append(kinds::MESSAGE, Some("outcome"), move || {
        other
            .steer_workflow(&key, steering("fresh", "New goal."))
            .unwrap();
    });
    assert!(matches!(
        f.engine.answer(&writer, "pilot", answer.clone()),
        Err(Error::PhaseExpired(reason)) if reason.contains("intent has changed")
    ));
    assert!(f.ids(&writer).iter().all(|id| id != "outcome"));
    answer.phase.as_mut().unwrap().epoch = 1;
    assert!(f.engine.answer(&writer, "pilot", answer).unwrap().new);
}

#[test]
fn a_message_between_participants_cannot_land_after_completion() {
    let log = Arc::new(InterruptedLog::default());
    let f = fixture(log.clone());
    *lock(&f.extension.critic) = true;
    let (_, writer) = drafting(&f);
    let critic = format!("{writer}:critic");
    complete_before_claim(&log, &f, writer.clone(), kinds::MESSAGE);
    let note = AgentMessage {
        text: "Late advice".into(),
        payload: Value::Null,
        key: None,
    };
    assert!(f.engine.message_agent(&critic, None, note).is_err());
    assert!(
        !f.texts(&writer)
            .iter()
            .any(|(_, text)| text == "Late advice")
    );
}

#[test]
#[ignore = "concurrent workflow performance probe"]
fn concurrent_workflow_starts() {
    for width in [1, 4, 16] {
        let f = fixture(memory());
        let chats: Vec<_> = (0..width).map(|n| format!("chat-{n}")).collect();
        for id in &chats {
            f.chat(id);
        }
        let start = std::time::Instant::now();
        std::thread::scope(|scope| {
            for id in &chats {
                scope.spawn(|| {
                    let run = f
                        .engine
                        .launch(id, Launch::new("review", json!({"topic":"logs"})))
                        .unwrap()
                        .id;
                    assert_eq!(f.turn(&run).ended, Ended::Waiting);
                });
            }
        });
        println!("{width} concurrent workflow starts {:?}", start.elapsed());
    }
}

#[test]
#[ignore = "scripted workflow performance probe"]
fn perf_probe_workflow() {
    let log = Arc::new(InterruptedLog::default());
    let f = fixture(log.clone());
    let (run, _) = drafting(&f);
    let mut samples = Vec::new();
    for i in 0..60 {
        f.engine
            .steer_workflow(&run, steering(&format!("note-{i}"), "Check one more file"))
            .unwrap();
        log.rows.store(0, std::sync::atomic::Ordering::Relaxed);
        let now = std::time::Instant::now();
        std::hint::black_box(f.engine.run(&run).unwrap());
        if i >= 30 {
            samples.push(now.elapsed());
        }
    }
    samples.sort();
    println!(
        "PERF workflow after steering median {:?}, last rows {}",
        samples[15],
        log.rows.load(std::sync::atomic::Ordering::Relaxed)
    );
}

#[test]
fn graph_replays_partial_joins_and_deliveries_after_the_host_changes() {
    use syzygy_runtime_engine::{FeedEndpoint, FeedRule, PhaseState};
    let f = fixture(memory());
    let sample = review(f.extension.clone(), "1");
    let PhaseKind::Agent(a) = sample.phase("draft").unwrap().kind.clone() else {
        panic!()
    };
    let mut def = Definition::new(
        "parallel",
        "1",
        "begin",
        vec![
            Phase::deterministic("begin"),
            Phase::agent("west", a.clone()),
            Phase::agent("north", a.clone()),
            Phase::agent("east", a),
            Phase::terminal("end", syzygy_runtime_engine::Outcome::Completed)
                .with_inputs(&["a", "b", "c"]),
        ],
    )
    .route("begin", "revise", &["west", "north", "east"])
    .route("west", "ok", &["end.a"])
    .route("north", "ok", &["end.b"])
    .route("east", "ok", &["end.c"])
    .with_extension(f.extension.clone());
    for (from, to) in [("west", "east"), ("west", "north"), ("north", "east")] {
        def.feeds.push(FeedRule {
            publisher: FeedEndpoint::root(from),
            subscriber: FeedEndpoint::root(to),
            projection: "tool_activity".into(),
        })
    }
    f.register(def);
    f.chat("main");
    let run = f
        .engine
        .launch("main", Launch::new("parallel", json!({})))
        .unwrap()
        .id;
    assert_eq!(f.turn(&run).ended, Ended::Waiting);
    let before = f.engine.workflow_graph(&run, None).unwrap();
    assert_eq!(before.run.active.len(), 3);
    assert_eq!(before.subscriptions.len(), 3);
    assert_eq!(before.phase_names().len(), 5);
    let west = agent(&run, "west", 1);
    let east = agent(&run, "east", 1);
    let north = agent(&run, "north", 1);
    assert_eq!(
        complete(&f, &west, "west1", json!({"target":"ok"})).ended,
        Ended::Completed
    );
    assert_eq!(f.turn(&run).ended, Ended::Waiting);
    let during = f.restarted().workflow_graph(&run, None).unwrap();
    assert_eq!(
        during.state("end"),
        PhaseState::Waiting {
            received: 1,
            required: 3
        }
    );
    assert_eq!(during.run.active.len(), 2);
    let updates = |id: &str| {
        f.engine
            .messages(id, Window::default())
            .unwrap()
            .into_iter()
            .filter(|m| m.source == "feed_event")
            .count()
    };
    let received = updates(&east);
    assert!(received > 0);
    let delivery = f
        .engine
        .messages(&east, Window::default())
        .unwrap()
        .into_iter()
        .find(|m| m.source == "feed_event")
        .unwrap();
    let subscription = during
        .subscriptions
        .iter()
        .find(|s| s.reader.id == east && s.publisher.id == west)
        .unwrap();
    assert_eq!(delivery.result("feedId"), Some(&json!(subscription.id)));
    assert_eq!(delivery.result("sourceConversationId"), Some(&json!(west)));
    assert_eq!(
        delivery.result("sourcePhaseAttemptId"),
        Some(&json!(subscription.publisher.attempt_id))
    );
    assert!(delivery.result("eventId").is_some_and(|v| v.is_string()));
    assert_eq!(delivery.result("payload"), Some(&serde_json::Value::Null));
    assert_eq!(received, updates(&north));
    assert_eq!(f.turn(&run).ended, Ended::Waiting);
    assert_eq!(received, updates(&east));
    assert!(
        during
            .subscriptions
            .iter()
            .filter(|s| s.publisher.id == west)
            .all(|s| s.closed && s.updates.len() == received)
    );
    complete(&f, &north, "north1", json!({"target":"ok"}));
    f.turn(&run);
    assert!(updates(&east) > received);
    complete(&f, &east, "east1", json!({"target":"ok"}));
    assert_eq!(f.turn(&run).ended, Ended::Completed);
    lock(&f.host.workflows).remove("parallel");
    let reloaded = f.restarted();
    let final_state = reloaded.workflow_graph(&run, None).unwrap();
    assert_eq!(final_state.state("end"), PhaseState::Complete);
    let at = reloaded
        .workflow_graph(&run, Some(before.run.cursor))
        .unwrap();
    assert_eq!(at.run.active.len(), 3);
    assert!(
        at.subscriptions
            .iter()
            .all(|s| s.updates.is_empty() && !s.closed)
    );
    assert_eq!(
        reloaded
            .workflow_graph(&run, Some(during.run.cursor))
            .unwrap()
            .state("end"),
        during.state("end")
    );
}

#[test]
fn a_live_subscription_is_attempt_scoped_when_the_publisher_is_reused() {
    use syzygy_runtime_engine::{FeedEndpoint, FeedRule, configuration::ReusePolicy};
    let f = fixture(memory());
    *lock(&f.extension.critic) = true;
    let mut d = review(f.extension.clone(), "1");
    let PhaseKind::Agent(a) = &mut d.phases[0].kind else {
        panic!()
    };
    a.reuse = ReusePolicy::Continue;
    d = d.route("draft", "again", &["draft"]);
    d.feeds.push(FeedRule {
        publisher: FeedEndpoint::root("draft"),
        subscriber: FeedEndpoint::participant("draft", "critic"),
        projection: "tool_activity".into(),
    });
    f.register(d);
    let (run, writer) = drafting(&f);
    let critic = format!("{writer}:critic");
    f.script.reply(
        "reply-live",
        "Examining.",
        &[("echo-live", "echo", r#"{"text":"sensitive output"}"#)],
    );
    f.script.reply(
        "reply-wait",
        "Asking.",
        &[("ask-live", "ask", r#"{"message":"Continue?"}"#)],
    );
    assert_eq!(f.turn(&writer).ended, Ended::NeedsInput);
    let g = f.engine.workflow_graph(&run, None).unwrap();
    assert_eq!(g.subscriptions.len(), 1);
    assert!(!g.subscriptions[0].closed);
    let feed = f.texts(&critic);
    assert!(feed.iter().any(|(_, s)| s.contains("echo")));
    assert!(!feed.iter().any(|(_, s)| s.contains("sensitive output")));
    f.engine
        .send(&writer, "input", "Proceed", Value::Null)
        .unwrap();
    complete(
        &f,
        &writer,
        "repeat",
        json!({"target":"again","text":"first"}),
    );
    assert_eq!(f.turn(&run).ended, Ended::Waiting);
    let g = f.restarted().workflow_graph(&run, None).unwrap();
    assert_eq!(g.subscriptions.len(), 2);
    let (old, new) = (&g.subscriptions[0], &g.subscriptions[1]);
    assert!(old.closed && !new.closed);
    assert_eq!(new.publisher.term, 2);
    assert_eq!(old.publisher.id, new.publisher.id);
    assert_ne!(old.id, new.id);
    assert!(new.updates.is_empty());
}
