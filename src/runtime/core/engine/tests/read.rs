//! Typed reads of what real turns write: events, the transcript fold and a
//! follow, on the in-memory log.

mod support;

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    thread,
    time::Duration,
};

use serde_json::{Value, json};
use support::{Gate, Step, fixture, incoming, reply};
use syzygy_runtime_contracts::model::ProviderError;
use syzygy_runtime_engine::{
    Action, Control, Kind, Lifecycle, NewConversation, Operation, Window,
    read::{
        Cause, ControlAction, Event, Fact, Interrupt, NoticeKind, RequestOutcome, Status,
        Transcript, failures,
    },
};
use syzygy_runtime_storage::{Log, MemoryLog};

fn memory() -> Arc<dyn Log> {
    Arc::new(MemoryLog::default())
}

fn facts(transcript: &Transcript, turn: usize) -> Vec<&'static str> {
    transcript.turns[turn]
        .events
        .iter()
        .map(|event| name(&event.fact))
        .collect()
}

fn name(fact: &Fact) -> &'static str {
    match fact {
        Fact::Definition(_) => "definition",
        Fact::ConfigCreated(_) => "config.created",
        Fact::ConfigChanged(_) => "config.changed",
        Fact::ConfigResolved(_) => "config.resolved",
        Fact::Environment(_) => "fact",
        Fact::Created(_) => "created",
        Fact::Bound(_) => "bound",
        Fact::Launched(_) => "launched",
        Fact::Attributes(_) => "attributes",
        Fact::Input(_) => "input",
        Fact::Reply(_) => "reply",
        Fact::RequestStarted(_) => "request_started",
        Fact::RequestEnded(_) => "request_ended",
        Fact::Output(_) => "output",
        Fact::CallStarted(_) => "call_started",
        Fact::Effect(_) => "effect",
        Fact::CallResult(_) => "call_result",
        Fact::Awaiting(_) => "awaiting",
        Fact::Returned(_) => "returned",
        Fact::Notice(_) => "notice",
        Fact::Status(_) => "status",
        Fact::Control(_) => "control",
        Fact::Checkpoint(_) => "checkpoint",
        Fact::Acknowledged(_) => "acknowledged",
        Fact::Phase(_) => "phase",
        Fact::Finished(_) => "finished",
        Fact::JobSubmitted(_) => "job_submitted",
        Fact::JobStarted(_) => "job_started",
        Fact::JobFinished(_) => "job_finished",
        Fact::Deleted(_) => "deleted",
        Fact::Other(_) => "other",
    }
}

fn notices(transcript: &Transcript) -> Vec<NoticeKind> {
    transcript
        .turns
        .iter()
        .flat_map(|turn| &turn.events)
        .filter_map(|event| match &event.fact {
            Fact::Notice(notice) => Some(notice.kind.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn workspace_reads_keep_first_operator_input_and_count_conversations_once() {
    use syzygy_runtime_engine::read::RequestUsage;
    let f = fixture(memory());
    f.chat("empty");
    f.chat("active");
    f.engine
        .deliver("active", incoming("context", "Other text", "tool"))
        .unwrap();
    for (id, text) in [("p1", "Opening"), ("p2", "Follow-up")] {
        f.script.reply(&format!("reply-{id}"), "Done.", &[]);
        f.engine.send("active", id, text, Value::Null).unwrap();
        f.turn("active");
    }
    let chats = f.engine.chat_summaries().unwrap();
    assert_eq!(chats.len(), 2);
    let find = |id: &str| chats.iter().find(|s| s.chat.id == id).unwrap();
    assert_eq!(find("empty").first_operator_text, None);
    assert_eq!(
        find("active").first_operator_text.as_deref(),
        Some("Opening")
    );
    assert_eq!(
        RequestUsage::conversations(&f.engine)
            .unwrap()
            .collect::<Vec<_>>(),
        ["active"]
    );
}

#[test]
fn scheduled_tool_input_starts_a_turn_but_attached_context_does_not() {
    let f = fixture(memory());
    f.chat("chat");
    f.engine
        .deliver("chat", incoming("tick-daily-1", "Run review", "tool"))
        .unwrap();
    f.engine
        .deliver(
            "chat",
            incoming("context-Incoming-1-c1", "Extra context", "tool"),
        )
        .unwrap();
    let transcript = f.engine.transcript("chat").unwrap();
    assert_eq!(transcript.turns.len(), 1);
    assert_eq!(transcript.turns[0].input.id(), "tick-daily-1");
    assert_eq!(facts(&transcript, 0), ["notice"]);
}

#[test]
fn calls_and_their_results_belong_to_the_turn_their_reply_answers() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.reply(
        "r1",
        "Checking.",
        &[("c1", "echo", r#"{"text":"one"}"#), ("c2", "missing", "{}")],
    );
    f.script.reply("r2", "Done.", &[]);
    f.engine
        .send("chat", "input-1", "Check things", Value::Null)
        .unwrap();
    f.turn("chat");

    let transcript = f.engine.transcript("chat").unwrap();
    assert_eq!(transcript.turns.len(), 1);
    let turn = &transcript.turns[0];
    assert_eq!(turn.input.id(), "input-1");
    assert_eq!(turn.end.map(|end| end.cause), Some(Cause::Replied));
    assert_eq!(turn.reply().map(|reply| reply.text()), Some("Done."));
    assert_eq!(turn.answer().map(|reply| reply.text()), Some("Done."));
    assert_eq!(
        facts(&transcript, 0),
        [
            "request_started",
            "reply",
            "request_ended",
            "call_started",
            "call_result",
            "call_started",
            "call_result",
            "request_started",
            "reply",
            "request_ended",
        ]
    );

    let first = &transcript.requests[0];
    assert!(first.start.own());
    assert_eq!(first.start.profile, "test-profile");
    assert_eq!(first.start.through, turn.input.position());
    assert_eq!(first.text, "Checking.", "streamed output is kept");
    let end = first.end.as_ref().unwrap();
    assert_eq!(end.outcome, RequestOutcome::Completed);
    let Some(Fact::Reply(asked)) = turn.events.get(1).map(|event| &event.fact) else {
        panic!("the reply follows its start");
    };
    assert_eq!(asked.invocation, first.start.invocation);
    assert_eq!(asked.calls[0].qualified(), "test.echo");
    assert!(!asked.completes());

    assert_eq!(transcript.calls.len(), 2);
    let echo = transcript.call("c1").unwrap();
    assert!(echo.started.is_some());
    let result = echo.result.as_ref().unwrap();
    assert!(result.ok);
    assert_eq!(result.output(), "one");
    assert_eq!(result.operation, Some(Operation::Read));
    let missing = transcript.call("c2").unwrap();
    assert!(missing.started.is_some(), "an unknown tool is claimed too");
    let failure = missing.result.as_ref().unwrap().failure.as_ref().unwrap();
    assert_eq!(failure.kind, "unknown_tool");
    assert_eq!(missing.turn, Some(0));
    assert_eq!(
        transcript.consumed(),
        transcript.requests[1].start.through,
        "the second request covered the results too"
    );
    assert_eq!(transcript.retry, None);
}

#[test]
fn events_read_every_entry_and_serialize_with_their_type() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.reply("r1", "Hello.", &[]);
    f.engine.send("chat", "input-1", "Hi", Value::Null).unwrap();
    f.turn("chat");

    let events = f.engine.events("chat", Window::default()).unwrap();
    let names: Vec<_> = events.iter().map(|event| name(&event.fact)).collect();
    assert_eq!(
        names,
        [
            "created",
            "input",
            "request_started",
            "config.created",
            "fact",
            "config.resolved",
            "output",
            "reply",
            "request_ended"
        ]
    );
    let Fact::Created(created) = &events[0].fact else {
        panic!("{:?}", events[0]);
    };
    assert_eq!(
        (created.kind, created.parent.as_deref()),
        (Kind::Chat, None)
    );
    assert!(matches!(events[3].fact, Fact::ConfigCreated(_)));
    f.engine
        .assignment_config("chat", events[5].position)
        .unwrap();
    let Fact::Output(output) = &events[6].fact else {
        panic!("{:?}", events[6]);
    };
    assert_eq!((output.offset, output.text.as_str()), (0, "Hello."));

    let reply = serde_json::to_value(&events[7]).unwrap();
    assert_eq!(reply["type"], "reply");
    assert_eq!(reply["id"], "reply:3");
    assert_eq!(reply["detail"]["invocation"], "3");
    assert_eq!(reply["detail"]["message"]["source"], "model");
    let end = serde_json::to_value(&events[8]).unwrap();
    assert_eq!(
        (end["type"].clone(), end["detail"]["outcome"].clone()),
        (json!("request_ended"), json!("completed"))
    );
    let transcript = serde_json::to_value(f.engine.transcript("chat").unwrap()).unwrap();
    assert_eq!(transcript["turns"][0]["end"]["cause"], "replied");
}

#[test]
fn steering_ends_the_first_turn_and_the_next_request_answers_the_second() {
    let f = fixture(memory());
    f.chat("chat");
    let gate = Gate::new();
    f.script.then(vec![
        Step::Text("Partial "),
        Step::Gate(Arc::clone(&gate)),
        Step::Text("answer"),
        Step::Complete(reply("r1", "Partial answer that never lands", &[])),
    ]);
    f.script.reply("r2", "Answering the new question.", &[]);
    f.engine
        .send("chat", "input-1", "First question", Value::Null)
        .unwrap();
    let engine = f.engine.clone();
    let running = thread::spawn(move || engine.turn("chat"));
    gate.reached();
    f.engine
        .send("chat", "input-2", "Actually, another question", Value::Null)
        .unwrap();
    gate.open();
    running.join().unwrap().unwrap();

    let transcript = f.engine.transcript("chat").unwrap();
    let [first, second] = &transcript.turns[..] else {
        panic!("{:?}", transcript.turns);
    };
    assert_eq!(first.end.map(|end| end.cause), Some(Cause::Steered));
    let partial = first.reply().unwrap();
    assert!(partial.interrupted && !partial.stopped && partial.failure.is_none());
    assert_eq!(partial.text(), "Partial answer");
    assert_eq!(
        transcript.requests[0].end.as_ref().unwrap().reason,
        Some(Interrupt::Steered)
    );
    assert_eq!(second.end.map(|end| end.cause), Some(Cause::Replied));
    assert_eq!(
        second.reply().map(|reply| reply.text()),
        Some("Answering the new question.")
    );
    assert_eq!(transcript.requests[1].turn, Some(1));
}

#[test]
fn a_stop_ends_the_open_turn_and_its_partial_reply_stays_with_it() {
    let f = fixture(memory());
    f.chat("chat");
    let gate = Gate::new();
    f.script.then(vec![
        Step::Text("Working"),
        Step::Gate(Arc::clone(&gate)),
        Step::Text(" on it"),
    ]);
    f.engine
        .send("chat", "input-1", "Do a long thing", Value::Null)
        .unwrap();
    let engine = f.engine.clone();
    let running = thread::spawn(move || engine.turn("chat"));
    gate.reached();
    f.engine
        .control("chat", Control::new(Action::Stop))
        .unwrap();
    gate.open();
    running.join().unwrap().unwrap();

    let transcript = f.engine.transcript("chat").unwrap();
    let turn = &transcript.turns[0];
    let end = turn.end.unwrap();
    assert_eq!(end.cause, Cause::Stopped);
    let stop = turn
        .events
        .iter()
        .find(|event| matches!(&event.fact, Fact::Control(control) if control.action == ControlAction::Stop))
        .unwrap();
    assert_eq!(end.position, stop.position, "the stop ended the turn");
    let partial = turn.reply().unwrap();
    assert!(partial.stopped);
    assert_eq!(
        turn.answer().map(|reply| reply.message.id()),
        Some(partial.message.id()),
        "the partial reply is what the stopped turn came to"
    );
    assert!(
        partial.message.position() > stop.position,
        "the partial reply lands after the stop and stays with its turn"
    );
}

#[test]
fn a_crash_leaves_an_interrupted_turn() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.then(vec![Step::Text("Half an ans"), Step::Panic]);
    f.engine
        .send("chat", "input-1", "Question", Value::Null)
        .unwrap();
    let crashed = catch_unwind(AssertUnwindSafe(|| f.engine.turn("chat")));
    assert!(crashed.is_err());
    let open = f.engine.transcript("chat").unwrap();
    assert!(open.turns[0].open(), "a dead worker's turn looks open");
    assert_eq!(open.requests[0].text, "Half an ans");

    f.turn("chat");
    let transcript = f.engine.transcript("chat").unwrap();
    let turn = &transcript.turns[0];
    assert_eq!(turn.end.map(|end| end.cause), Some(Cause::Interrupted));
    let failure = turn.reply().unwrap().failure.as_ref().unwrap();
    assert_eq!(failure.kind, failures::INTERRUPTED);
    assert_eq!(
        transcript.requests[0].end.as_ref().unwrap().reason,
        Some(Interrupt::Recovered)
    );
    assert!(notices(&transcript).contains(&NoticeKind::Interrupted));
}

#[test]
fn failures_announce_retries_until_a_continuation_succeeds() {
    let f = fixture(memory());
    f.chat("chat");
    let unavailable = || ProviderError::transient("overloaded").with_status(503);
    for _ in 0..4 {
        f.script.then(vec![Step::Fail(unavailable())]);
    }
    f.engine
        .send("chat", "input-1", "Hello?", Value::Null)
        .unwrap();
    f.turn("chat");

    let transcript = f.engine.transcript("chat").unwrap();
    let turn = &transcript.turns[0];
    assert!(turn.open(), "a scheduled continuation keeps the turn open");
    let kinds = notices(&transcript);
    assert_eq!(kinds.len(), 4);
    let NoticeKind::Recovery {
        attempt, failure, ..
    } = &kinds[0]
    else {
        panic!("{kinds:?}");
    };
    assert_eq!(*attempt, 1);
    let failure = failure.as_ref().unwrap();
    assert_eq!(
        (failure.kind.as_str(), failure.status, failure.recoverable),
        (failures::REJECTED, Some(503), true)
    );
    assert!(matches!(
        &kinds[3],
        NoticeKind::Continuation { attempt: 1, .. }
    ));
    let retry = transcript.retry.as_ref().unwrap();
    assert!(retry.later);
    assert_eq!(retry.attempt, 1);
    let Some(Status::Retry { at, .. }) = &transcript.status else {
        panic!("{:?}", transcript.status);
    };
    assert_eq!(retry.at, *at);
    assert_eq!(f.engine.status("chat").unwrap(), transcript.status);
    assert_eq!(
        transcript
            .requests
            .iter()
            .map(|request| request.end.as_ref().unwrap().outcome.clone())
            .collect::<Vec<_>>(),
        vec![RequestOutcome::Failed; 4]
    );

    f.clock.advance(Duration::from_secs(30));
    f.script.reply("r1", "Back again.", &[]);
    f.turn("chat");
    let transcript = f.engine.transcript("chat").unwrap();
    assert_eq!(transcript.retry, None);
    assert_eq!(
        transcript.turns[0].end.map(|end| end.cause),
        Some(Cause::Replied)
    );
}

#[test]
fn a_blocked_agent_ends_its_turn_and_its_parent_hears_of_it() {
    let f = fixture(memory());
    f.chat("chat");
    let child = NewConversation {
        messages: vec![incoming("assignment", "Summarise the notes.", "parent")],
        ..NewConversation::child(
            "child",
            Kind::Agent,
            "chat",
            json!(syzygy_runtime_engine::Agent {
                returns_to: Some("chat".into()),
                ..syzygy_runtime_engine::Agent::new(
                    "researcher",
                    syzygy_runtime_engine::InputKind::Conversation
                )
            }),
        )
    };
    assert!(f.engine.create(child).unwrap());
    f.script.then(vec![Step::Refuse(
        ProviderError::rejected("context too long").with_status(400),
    )]);
    f.turn("child");

    let transcript = f.engine.transcript("child").unwrap();
    let names: Vec<_> = transcript
        .other
        .iter()
        .map(|event| name(&event.fact))
        .collect();
    assert_eq!(
        names,
        [
            "created",
            "bound",
            "config.created",
            "fact",
            "config.resolved"
        ]
    );
    let Fact::Created(created) = &transcript.other[0].fact else {
        panic!();
    };
    assert_eq!(
        (created.kind, created.parent.as_deref()),
        (Kind::Agent, Some("chat"))
    );
    let turn = &transcript.turns[0];
    assert_eq!(turn.input.source, "parent");
    assert_eq!(turn.end.map(|end| end.cause), Some(Cause::Blocked));
    let Some(Status::Blocked {
        position, failure, ..
    }) = &transcript.status
    else {
        panic!("{:?}", transcript.status);
    };
    assert_eq!(*position, Some(turn.input.position()));
    assert_eq!(failure.as_ref().unwrap().status, Some(400));
    assert_eq!(f.engine.status("child").unwrap(), transcript.status);
    assert_eq!(f.engine.status("chat").unwrap(), None);
    assert!(matches!(
        notices(&transcript)[..],
        [NoticeKind::Blocked { input: Some(_), .. }]
    ));

    let parent = f.engine.transcript("chat").unwrap();
    assert!(parent.turns.is_empty());
    let [event] = &parent.other[1..] else {
        panic!("{:?}", parent.other);
    };
    let Fact::Notice(notice) = &event.fact else {
        panic!("{event:?}");
    };
    assert!(matches!(
        &notice.kind,
        NoticeKind::ChildBlocked { child, role, .. } if child == "child" && role == "researcher"
    ));
}

#[test]
fn an_awaited_return_is_answered_and_the_turn_goes_on() {
    let f = fixture(memory());
    f.chat("chat");
    f.script
        .reply("r1", "Submitting.", &[("c1", "submit", "{}")]);
    f.script.reply("r2", "Waiting for the job.", &[]);
    f.engine
        .send("chat", "input-1", "Run the job", Value::Null)
        .unwrap();
    f.turn("chat");
    let waiting = f.engine.transcript("chat").unwrap();
    let [awaited] = &waiting.returns[..] else {
        panic!("{:?}", waiting.returns);
    };
    assert_eq!(
        (
            awaited.awaiting.handle.as_str(),
            awaited.awaiting.kind.as_str()
        ),
        ("job-c1", "job")
    );
    assert_eq!(awaited.awaiting.call_id.as_deref(), Some("c1"));
    assert_eq!((awaited.turn, awaited.answered), (Some(0), None));
    let pending = waiting.call("c1").unwrap().result.as_ref().unwrap();
    assert_eq!(pending.pending.as_ref().unwrap().handle, "job-c1");
    assert_eq!(
        waiting.turns[0].end.map(|end| end.cause),
        Some(Cause::Replied)
    );

    f.script.reply("r3", "The job said 42.", &[]);
    f.engine
        .answer("chat", "job-c1", incoming("job-1-result", "42", "tool"))
        .unwrap();
    f.turn("chat");
    let transcript = f.engine.transcript("chat").unwrap();
    assert!(transcript.returns[0].answered.is_some());
    assert_eq!(transcript.turns.len(), 1, "a return opens no turn");
    let turn = &transcript.turns[0];
    let returned = turn
        .events
        .iter()
        .find_map(|event| match &event.fact {
            Fact::Returned(returned) => Some(returned),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        (
            returned.handle.as_str(),
            returned.child.as_str(),
            returned.term
        ),
        ("job-c1", "job-c1", 1)
    );
    assert_eq!(turn.end.map(|end| end.cause), Some(Cause::Replied));
    assert_eq!(
        turn.reply().map(|reply| reply.text()),
        Some("The job said 42.")
    );
}

#[test]
fn a_terminal_call_ends_the_turn() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.reply(
        "r1",
        "Finishing.",
        &[("c1", "finish", "{}"), ("c2", "count", "{}")],
    );
    f.engine
        .send("chat", "input-1", "Wrap up", Value::Null)
        .unwrap();
    f.turn("chat");
    let transcript = f.engine.transcript("chat").unwrap();
    let end = transcript.turns[0].end.unwrap();
    assert_eq!(end.cause, Cause::Terminal);
    let finish = transcript.call("c1").unwrap().result.as_ref().unwrap();
    assert!(finish.terminal);
    assert_eq!(end.position, finish.message.position());
}

#[test]
fn acknowledged_input_ends_its_turn_without_a_request() {
    let f = fixture(memory());
    f.chat("chat");
    let landed = f
        .engine
        .send("chat", "imported", "Seen long ago", Value::Null)
        .unwrap();
    f.engine.acknowledge("chat", landed.position).unwrap();
    let transcript = f.engine.transcript("chat").unwrap();
    assert_eq!(
        transcript.turns[0].end.map(|end| end.cause),
        Some(Cause::Acknowledged)
    );
    assert_eq!(transcript.acknowledged, Some(landed.position));
    assert_eq!(transcript.consumed(), landed.position);
}

#[test]
fn input_a_request_answers_with_newer_input_joins_that_turn() {
    let f = fixture(memory());
    f.chat("chat");
    f.engine.send("chat", "one", "First", Value::Null).unwrap();
    f.engine.send("chat", "two", "Second", Value::Null).unwrap();
    f.script.reply("r1", "Both answered.", &[]);
    f.turn("chat");
    let transcript = f.engine.transcript("chat").unwrap();
    let causes: Vec<_> = transcript
        .turns
        .iter()
        .map(|turn| turn.end.map(|end| end.cause))
        .collect();
    assert_eq!(causes, [Some(Cause::Joined), Some(Cause::Replied)]);
    assert_eq!(transcript.requests[0].turn, Some(1));
}

#[test]
fn a_cancelled_agent_ends_every_open_turn() {
    let f = fixture(memory());
    f.chat("chat");
    let child = NewConversation {
        messages: vec![incoming("assignment", "Wait for me.", "parent")],
        ..NewConversation::child(
            "child",
            Kind::Agent,
            "chat",
            json!(syzygy_runtime_engine::Agent {
                ..syzygy_runtime_engine::Agent::new(
                    "helper",
                    syzygy_runtime_engine::InputKind::Conversation
                )
            }),
        )
    };
    assert!(f.engine.create(child).unwrap());
    f.engine
        .control("child", Control::new(Action::Cancel))
        .unwrap();
    f.turn("child");
    let transcript = f.engine.transcript("child").unwrap();
    assert_eq!(
        transcript.turns[0].end.map(|end| end.cause),
        Some(Cause::Cancelled)
    );
    if let Some(Status::Ended { outcome, term, .. }) = &transcript.status {
        assert_eq!((*outcome, *term), (Lifecycle::Cancelled, 1));
    }
}

#[test]
fn a_follow_yields_what_lands_in_the_conversations_it_follows() {
    let f = fixture(memory());
    f.chat("chat");
    f.chat("other");
    let mut follow = f.engine.follow().unwrap();
    follow.add("chat", 0);
    let created = follow.next(Duration::ZERO).unwrap();
    assert_eq!(
        created
            .iter()
            .map(|event| name(&event.fact))
            .collect::<Vec<_>>(),
        ["created"]
    );
    assert_eq!(follow.position("chat"), Some(created[0].position));
    assert!(follow.next(Duration::from_millis(20)).unwrap().is_empty());

    f.engine
        .send("other", "elsewhere", "Not followed", Value::Null)
        .unwrap();
    let engine = f.engine.clone();
    let sender = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        engine
            .send("chat", "input-1", "Hello", Value::Null)
            .unwrap();
    });
    let mut landed: Vec<Event> = Vec::new();
    for _ in 0..50 {
        landed.extend(follow.next(Duration::from_millis(100)).unwrap());
        if !landed.is_empty() {
            break;
        }
    }
    sender.join().unwrap();
    let [event] = &landed[..] else {
        panic!("{landed:?}");
    };
    assert_eq!(
        (event.conversation.as_str(), event.id.as_str()),
        ("chat", "input-1")
    );
    assert!(matches!(&event.fact, Fact::Input(input) if input.source == "operator"));

    follow.add("other", 0);
    let other = follow.next(Duration::ZERO).unwrap();
    assert_eq!(
        other
            .iter()
            .map(|event| event.id.as_str())
            .collect::<Vec<_>>(),
        ["syzygy.conversation", "elsewhere"]
    );
    follow.remove("other");
    assert_eq!(follow.position("other"), None);
}
