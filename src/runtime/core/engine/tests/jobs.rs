//! Jobs a conversation hands off, and the records deleted conversations
//! leave, on the in-memory log.

mod support;

use std::sync::Arc;

use serde_json::{Map, Value, json};
use support::{Step, fixture};
use syzygy_runtime_contracts::{
    MessageDirection,
    model::{ModelItem, ProviderError},
    session::{MessageContent, SessionMessage},
};
use syzygy_runtime_engine::{
    Activity, Delivery, Error, Job, JobEnd, JobStart, JobState, Kind, NewConversation, Window,
    read::{Event, Fact},
    sources,
};
use syzygy_runtime_storage::{Log, MemoryLog, Metadata};

fn memory() -> Arc<dyn Log> {
    Arc::new(MemoryLog::default())
}

fn job_facts(events: &[Event]) -> Vec<&Fact> {
    events
        .iter()
        .map(|event| &event.fact)
        .filter(|fact| {
            matches!(
                fact,
                Fact::JobSubmitted(_) | Fact::JobStarted(_) | Fact::JobFinished(_)
            )
        })
        .collect()
}

#[test]
fn due_prompts_coalesce_across_hosts_and_never_become_operator_input() {
    use syzygy_runtime_engine::ToolContext;
    use syzygy_runtime_storage::Write;
    let log = memory();
    let f = fixture(log.clone());
    f.chat("chat");
    let other = fixture(log.clone());
    for (key, repeat) in [("once", false), ("repeat", true)] {
        let ctx = ToolContext {
            assignment: None,
            engine: f.engine.clone(),
            workspace: "tests".into(),
            chat: "chat".into(),
            conversation: "chat".into(),
            kind: Kind::Chat,
            agent: None,
            workflow: None,
            actor: None,
            invocation: "1".into(),
            request_message: "request".into(),
            call_id: key.into(),
            tool: "schedule".into(),
            idempotency_key: key.into(),
        };
        let (_, append) = ctx
            .schedule("* * * * *", key, repeat, true, Default::default())
            .unwrap();
        log.append(
            "tests",
            &[Write {
                conversation: "chat",
                after: None,
                entries: &append.entries,
            }],
        )
        .unwrap();
    }
    f.engine.tick_schedules().unwrap();
    assert!(
        f.engine
            .messages("chat", Window::default())
            .unwrap()
            .is_empty()
    );
    for host in [&f, &other] {
        host.clock.advance(std::time::Duration::from_secs(300));
        host.engine.tick_schedules().unwrap();
    }
    let deliveries = f.engine.messages("chat", Window::default()).unwrap();
    assert_eq!(deliveries.len(), 2);
    assert!(
        deliveries
            .iter()
            .all(|m| m.source == sources::TOOL && m.wake)
    );
    assert_eq!(other.engine.schedules("chat").unwrap().len(), 1);
    other.clock.advance(std::time::Duration::from_secs(60));
    other.engine.tick_schedules().unwrap();
    assert_eq!(
        f.engine.messages("chat", Window::default()).unwrap().len(),
        3
    );
}

#[test]
fn a_job_lives_in_its_conversation_from_submission_to_its_end() {
    let f = fixture(memory());
    f.chat("chat");
    let job = Job::new("study-1", "run_study").with_detail(json!({"by": "operator"}));
    let submitted = f.engine.submit("chat", job.clone()).unwrap();
    assert_eq!(submitted.state, JobState::Submitted);
    assert_eq!(submitted.conversation, "chat");

    let started = f
        .engine
        .start_job(JobStart {
            id: "study-1".into(),
            detail: json!({"at": "t1"}),
        })
        .unwrap();
    assert_eq!(started.state, JobState::Running);

    // A failure can be corrected by the real outcome arriving later; a
    // success is final.
    let failed = f
        .engine
        .finish_job(JobEnd::failed("study-1", "harness unreachable"))
        .unwrap();
    assert_eq!(failed.state, JobState::Failed);
    let succeeded = f
        .engine
        .finish_job(JobEnd::succeeded("study-1", json!({"sharpe": 1.2})))
        .unwrap();
    assert_eq!(succeeded.state, JobState::Succeeded);
    assert_eq!(
        succeeded.end.as_ref().map(|end| &end.result),
        Some(&json!({"sharpe": 1.2}))
    );
    let after = f
        .engine
        .finish_job(JobEnd::failed("study-1", "late failure"))
        .unwrap();
    assert_eq!(after, succeeded);

    assert_eq!(f.engine.job("study-1").unwrap(), Some(succeeded.clone()));
    assert_eq!(
        f.engine.jobs(Some("chat")).unwrap(),
        std::slice::from_ref(&succeeded)
    );
    assert_eq!(f.engine.jobs(None).unwrap(), [succeeded]);
    assert_eq!(f.engine.job("missing").unwrap(), None);

    let events = f.engine.events("chat", Window::default()).unwrap();
    let facts = job_facts(&events);
    assert_eq!(facts.len(), 4);
    assert_eq!(facts[0], &Fact::JobSubmitted(job));
    assert!(matches!(facts[1], Fact::JobStarted(start) if start.detail == json!({"at": "t1"})));
    assert!(matches!(facts[2], Fact::JobFinished(end) if !end.ok));
    assert!(matches!(facts[3], Fact::JobFinished(end) if end.ok));
    let wire = serde_json::to_value(&events.last().unwrap().fact).unwrap();
    assert_eq!(wire["type"], "job_finished");
    assert_eq!(wire["detail"]["result"], json!({"sharpe": 1.2}));
}

/// A tool's notice about a background task, as the shared tools word one.
fn task_notice(id: &str, field: &str) -> Delivery {
    let content = MessageContent::new("news", sources::TOOL, None, None, vec![]).unwrap();
    let direction = if field == "monitor_event" {
        MessageDirection::Incoming
    } else {
        MessageDirection::Instruction
    };
    let message = SessionMessage::new(id, direction, Arc::new(content), 0).unwrap();
    Delivery::new(message, sources::TOOL).data(json!({field: id}))
}

#[test]
fn news_of_a_background_task_wakes_an_idle_conversation_once() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.reply("r1", "Started it.", &[]);
    f.engine
        .send("chat", "input-1", "Run the tests", Value::Null)
        .unwrap();
    f.turn("chat");
    let idle = || {
        assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
        assert_eq!(f.engine.woken("chat").unwrap(), None);
    };
    idle();

    // A task stopped on purpose, or any other instruction, starts nothing.
    for id in ["stopped", "ended"] {
        f.engine.submit("chat", Job::new(id, "shell")).unwrap();
    }
    let stopped = task_notice("stopped", "job_wakeup").quiet();
    f.engine
        .finish_job_with(JobEnd::failed("stopped", "stopped"), &stopped)
        .unwrap();
    f.engine
        .deliver("chat", task_notice("instruction", "other"))
        .unwrap();
    idle();

    // The end and its notice land together, so no request sees only one.
    let before = f.engine.entries("chat", Window::default()).unwrap().len() as u64;
    let end = JobEnd::succeeded("ended", Value::Null);
    let tracked = f
        .engine
        .finish_job_with(end, &task_notice("ended", "job_wakeup"))
        .unwrap();
    assert_eq!(tracked.state, JobState::Succeeded);
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Runnable);
    assert_eq!(f.engine.woken("chat").unwrap(), Some(before + 2));
    f.script.reply("r2", "They passed.", &[]);
    assert_eq!(f.turn("chat").requests, 1);
    idle();

    f.engine
        .deliver("chat", task_notice("event-1", "monitor_event"))
        .unwrap();
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Runnable);
    f.script.reply("r3", "Noted.", &[]);
    f.turn("chat");
    idle();
    // Claude answers only a user turn, never an instruction after its reply.
    let asked = f.script.requests().pop().unwrap();
    assert!(
        matches!(asked.last(), Some(ModelItem::User(_))),
        "{asked:?}"
    );

    // What the operator types is theirs to start.
    f.engine
        .send("chat", "input-2", "Thanks", Value::Null)
        .unwrap();
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Runnable);
    assert_eq!(f.engine.woken("chat").unwrap(), None);
}

#[test]
fn news_of_a_background_task_does_not_cut_a_retry_short() {
    let f = fixture(memory());
    f.chat("chat");
    for _ in 0..8 {
        f.script
            .then(vec![Step::Fail(ProviderError::transient("overloaded"))]);
    }
    f.engine
        .send("chat", "input-1", "Hello", Value::Null)
        .unwrap();
    f.turn("chat");
    let waiting = f.engine.activity("chat").unwrap();
    assert!(matches!(waiting, Activity::Scheduled(_)), "{waiting:?}");
    for n in 0..3 {
        let event = task_notice(&format!("event-{n}"), "monitor_event");
        f.engine.deliver("chat", event).unwrap();
    }
    assert_eq!(f.engine.activity("chat").unwrap(), waiting);
    assert_eq!(f.engine.woken("chat").unwrap(), None);
    f.engine
        .send("chat", "input-2", "Now?", Value::Null)
        .unwrap();
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Runnable);
}

#[test]
fn a_job_id_names_one_job_and_steps_follow_its_state() {
    let f = fixture(memory());
    f.chat("chat");
    f.chat("other");
    let job = Job::new("job-1", "backtest");
    f.engine.submit("chat", job.clone()).unwrap();
    // The same submission joins the first.
    assert_eq!(
        f.engine.submit("chat", job.clone()).unwrap().state,
        JobState::Submitted
    );
    for other in [("chat", Job::new("job-1", "sweep")), ("other", job.clone())] {
        assert!(matches!(
            f.engine.submit(other.0, other.1),
            Err(Error::Conflict(_))
        ));
    }
    assert!(matches!(
        f.engine.submit("missing", Job::new("job-2", "backtest")),
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        f.engine.submit("chat", Job::new(" ", "backtest")),
        Err(Error::Invalid(_))
    ));
    let start = JobStart {
        id: "job-1".into(),
        detail: Value::Null,
    };
    f.engine.start_job(start.clone()).unwrap();
    // Starting it again returns it; a job that ended cannot start.
    assert_eq!(
        f.engine.start_job(start.clone()).unwrap().state,
        JobState::Running
    );
    f.engine
        .finish_job(JobEnd::succeeded("job-1", Value::Null))
        .unwrap();
    assert!(matches!(f.engine.start_job(start), Err(Error::Invalid(_))));
    assert!(matches!(
        f.engine
            .finish_job(JobEnd::succeeded("unknown", Value::Null)),
        Err(Error::NotFound(_))
    ));
    // A job can end without having started.
    f.engine
        .submit("other", Job::new("job-3", "backtest"))
        .unwrap();
    let ended = f
        .engine
        .finish_job(JobEnd::failed("job-3", "cancelled before it ran"))
        .unwrap();
    assert_eq!(ended.state, JobState::Failed);
    assert_eq!(ended.start, None);
    let ids: Vec<String> = f
        .engine
        .jobs(None)
        .unwrap()
        .into_iter()
        .map(|tracked| tracked.job.id)
        .collect();
    assert_eq!(ids, ["job-1", "job-3"]);
}

#[test]
fn a_deleted_chat_keeps_its_record_and_its_id() {
    let f = fixture(memory());
    let mut attributes = Map::new();
    attributes.insert("title".into(), json!("Research"));
    f.engine
        .create_chat("chat", Metadata::new(), attributes)
        .unwrap();
    f.engine
        .create(NewConversation::child(
            "child",
            Kind::Agent,
            "chat",
            json!(syzygy_runtime_engine::Agent {
                ..syzygy_runtime_engine::Agent::new(
                    "helper",
                    syzygy_runtime_engine::InputKind::Conversation
                )
            }),
        ))
        .unwrap();
    f.chat("kept");

    // Marking it deleted hides it at once and keeps its entries for the host.
    let record = f.engine.mark_deleted("chat").unwrap();
    assert_eq!(record.id, "chat");
    assert_eq!(record.kind, "chat");
    assert_eq!(record.attributes.get("title"), Some(&json!("Research")));
    assert_eq!(f.engine.mark_deleted("chat").unwrap(), record);
    assert!(matches!(f.engine.chat("chat"), Err(Error::NotFound(_))));
    let live: Vec<String> = f
        .engine
        .chats()
        .unwrap()
        .into_iter()
        .map(|chat| chat.id)
        .collect();
    assert_eq!(live, ["kept"]);
    assert_eq!(f.engine.tree("chat").unwrap(), ["chat", "child"]);

    f.engine.delete("chat").unwrap();
    for id in ["chat", "child"] {
        assert!(matches!(f.engine.conversation(id), Err(Error::NotFound(_))));
    }
    // Deleting it again does nothing, and its record outlives it.
    f.engine.delete("chat").unwrap();
    assert_eq!(f.engine.deleted("chat").unwrap(), Some(record.clone()));
    assert_eq!(f.engine.deletions().unwrap(), [record]);
    assert_eq!(f.engine.deleted("kept").unwrap(), None);
    assert!(matches!(
        f.engine.create_chat("chat", Metadata::new(), Map::new()),
        Err(Error::Conflict(_))
    ));
    // A tree deleted in one step leaves a record too.
    f.engine.delete("kept").unwrap();
    assert!(f.engine.deleted("kept").unwrap().is_some());
    assert!(f.engine.chats().unwrap().is_empty());
}

#[test]
fn active_jobs_without_an_awaiting_entry_block_durable_checkpoints() {
    let f = fixture(memory());
    f.chat("chat");
    f.engine
        .submit("chat", Job::new("external", "submit"))
        .unwrap();
    assert!(f.engine.durable_checkpoint(vec![]).is_err());
    f.engine
        .start_job(JobStart {
            id: "external".into(),
            detail: Value::Null,
        })
        .unwrap();
    assert!(f.engine.durable_checkpoint(vec![]).is_err());
    f.engine
        .finish_job(JobEnd::succeeded("external", Value::Null))
        .unwrap();
    f.engine.durable_checkpoint(vec![]).unwrap();
}
