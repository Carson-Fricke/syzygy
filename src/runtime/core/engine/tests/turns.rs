//! Turns on the in-memory log: replies, tool calls, asynchronous results,
//! steering, recovery after a crash, provider retries, continuations and
//! blocks, idempotent delivery, and the ways a batch of calls ends early.

mod support;

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, atomic::Ordering},
    thread,
    time::{Duration, UNIX_EPOCH},
};

use serde_json::{Map, Value, json};
use support::{Gate, Step, fixture, fixture_with, incoming, lock, reply, texts_of};
use syzygy_runtime_contracts::{
    MessageDirection, OutputChannel,
    model::{ModelItem, ProviderError, TokenUsage, Tool},
    session::{self, MessageContent, SessionMessage},
};
use syzygy_runtime_engine::{
    Action, Activity, Control, Delivery, Ended, Error, Kind, NewConversation, Operation,
    ToolContext, ToolOutcome, ToolSet, ToolSpec, Window, ids, kinds,
    read::{Awaiting, Fact},
};
use syzygy_runtime_storage::{Log, MemoryLog, Metadata, NewEntry, Write};

fn memory() -> Arc<dyn Log> {
    Arc::new(MemoryLog::default())
}

#[test]
fn a_plain_reply_streams_durable_output_and_replays_natively() {
    support::plain_reply(memory());
}

#[test]
fn a_silent_reply_finishes_once_and_the_next_turn_replays_it_without_a_retry() {
    for thinking in [false, true] {
        let f = fixture(memory());
        f.chat("chat");
        let mut frames = Vec::new();
        if thinking {
            frames.push(Step::Reasoning("Considering the instruction."));
        }
        frames.push(Step::Complete(reply("silent", "", &[])));
        f.script.then(frames);
        f.engine
            .send("chat", "input", "Say nothing at all", Value::Null)
            .unwrap();
        let outcome = f.turn("chat");
        assert_eq!(
            (outcome.ended, outcome.requests, outcome.calls),
            (Ended::Idle, 1, 0)
        );
        assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
        assert_eq!(f.newest("chat", kinds::MODEL_END)["outcome"], "completed");
        assert_eq!(f.turn("chat").requests, 0);
        assert_eq!(f.script.count(), 1);

        f.script.reply("next", "Hello", &[]);
        f.engine
            .send("chat", "follow-up", "Say hello", Value::Null)
            .unwrap();
        assert_eq!(f.turn("chat").ended, Ended::Idle);
        let requests = f.script.requests();
        assert_eq!(requests.len(), 2);
        let [_, ModelItem::Assistant { reply, .. }, ModelItem::User(_)] = requests[1].as_slice()
        else {
            panic!("expected one settled assistant reply followed by the next prompt");
        };
        assert!(reply.text.is_empty() && reply.calls.is_empty());
        assert_eq!(reply.replay["native"], "silent");
    }
}

#[test]
fn tool_calls_are_checked_claimed_and_answered_once_each() {
    support::tool_calls(memory());
}

#[test]
fn a_result_keeps_its_parts_and_its_effects_land_beside_the_call() {
    support::tool_parts_and_effects(memory());
}

#[test]
fn a_joined_request_or_tool_claim_never_authorizes_dispatch() {
    for kind in [kinds::MODEL, kinds::CALL] {
        let log = Arc::new(support::InterruptedLog::default());
        let f = fixture(log.clone());
        f.chat("chat");
        f.engine.send("chat", "ask", "Count", Value::Null).unwrap();
        f.script.reply("r1", "Counting.", &[("c1", "count", "{}")]);
        *lock(&log.join) = Some(kind);
        assert!(matches!(f.engine.turn("chat"), Err(Error::Lost)));
        assert_eq!(f.engine.activity("chat").unwrap(), Activity::InFlight);
        assert!(f.turn("chat").recovered);
        assert_eq!(f.script.count(), usize::from(kind == kinds::CALL));
        assert_eq!(f.runs.load(Ordering::SeqCst), 0);
        assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
    }
}

#[test]
fn a_provider_reply_cannot_publish_after_its_turn_loses_the_hold() {
    let log = Arc::new(support::InterruptedLog::default());
    let f = fixture_with(log.clone(), |settings| {
        settings.poll = Duration::from_secs(30);
    });
    f.chat("chat");
    f.engine.send("chat", "ask", "Count", Value::Null).unwrap();
    let paused = Gate::new();
    f.script.then(vec![
        Step::Gate(Arc::clone(&paused)),
        Step::Complete(reply("r1", "Counting.", &[("c1", "count", "{}")])),
    ]);
    let engine = f.engine.clone();
    let running = thread::spawn(move || engine.turn("chat"));
    paused.reached();
    log.disconnected.store(true, Ordering::SeqCst);
    paused.open();
    assert!(matches!(running.join().unwrap(), Err(Error::Lost)));
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::InFlight);
    assert_eq!(f.texts("chat").len(), 1, "only the input was committed");
    log.disconnected.store(false, Ordering::SeqCst);
    assert!(f.turn("chat").recovered);
    assert_eq!(f.script.count(), 1);
    assert_eq!(f.runs.load(Ordering::SeqCst), 0);
}

#[test]
fn an_asynchronous_result_arriving_later_wakes_the_conversation() {
    support::async_result(memory());
}

#[test]
fn returns_announced_outside_a_call_keep_the_conversation_waiting() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.reply("r1", "Submitted.", &[]);
    f.engine
        .send("chat", "input-1", "Submit the jobs", Value::Null)
        .unwrap();
    assert_eq!(f.turn("chat").ended, Ended::Idle);
    let jobs = [Awaiting::new("job-1", "job"), Awaiting::new("job-2", "job")];
    assert_eq!(f.engine.expect("chat", &jobs).unwrap(), ["job-1", "job-2"]);
    assert!(
        f.engine.expect("chat", &jobs).unwrap().is_empty(),
        "each return is awaited once"
    );
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Waiting);

    f.engine
        .answer(
            "chat",
            "job-1",
            incoming("done-1", "Job 1 finished", "tool"),
        )
        .unwrap();
    f.script.reply("r2", "One done.", &[]);
    assert_eq!(f.turn("chat").ended, Ended::Waiting, "job-2 is still out");
    f.engine
        .answer(
            "chat",
            "job-2",
            incoming("done-2", "Job 2 finished", "tool"),
        )
        .unwrap();
    f.script.reply("r3", "Both done.", &[]);
    assert_eq!(f.turn("chat").ended, Ended::Idle);
    assert_eq!(f.script.count(), 3);
}

#[test]
fn a_reply_the_log_refuses_ends_its_request_without_a_retry() {
    let f = fixture(memory());
    f.chat("chat");
    let landed = f
        .engine
        .send("chat", "input-1", "Question", Value::Null)
        .unwrap();
    // Something else holds the id the reply will take.
    let taken = NewEntry::new(
        format!("reply:{}", landed.position + 2),
        "foreign",
        json!({}),
    );
    f.engine
        .log()
        .append(
            f.engine.workspace(),
            &[Write {
                conversation: "chat",
                after: None,
                entries: &[taken],
            }],
        )
        .unwrap();
    f.script.reply("r1", "Lost answer.", &[]);
    assert!(matches!(f.engine.turn("chat"), Err(Error::Conflict(_))));
    let end = f.newest("chat", kinds::MODEL_END);
    assert_eq!(
        (end["outcome"].clone(), end["reason"].clone()),
        (json!("interrupted"), json!("unrecorded"))
    );
    assert_eq!(end["failure"]["kind"], "output_unrecorded");
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
    assert_eq!(f.turn("chat").requests, 0, "the request is not retried");
}

#[test]
fn acknowledged_input_is_consumed_without_a_model_request() {
    let f = fixture(memory());
    f.chat("chat");
    let landed = f
        .engine
        .send("chat", "imported", "Seen long ago", Value::Null)
        .unwrap();
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Runnable);
    f.engine.acknowledge("chat", landed.position).unwrap();
    f.engine.acknowledge("chat", landed.position).unwrap();
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
    assert!(matches!(
        f.engine.acknowledge("chat", landed.position + 10),
        Err(Error::Invalid(_))
    ));
    f.engine
        .send("chat", "fresh", "New question", Value::Null)
        .unwrap();
    f.script.reply("r1", "Answer.", &[]);
    assert_eq!(f.turn("chat").requests, 1);
    let seen = texts_of(&f.script.requests()[0]);
    assert!(seen.iter().any(|text| text.contains("Seen long ago")));
}

#[test]
fn a_call_the_host_runs_elsewhere_is_awaited_and_never_run() {
    let f = fixture(memory());
    f.chat("chat");
    let mut call = Awaiting::new("c1", "call");
    call.call_id = Some("c1".into());
    call.tool = Some("count".into());
    f.engine.expect("chat", &[call]).unwrap();
    f.script
        .reply("r1", "Counting elsewhere.", &[("c1", "count", "{}")]);
    f.engine
        .send("chat", "input-1", "Count", Value::Null)
        .unwrap();
    let outcome = f.turn("chat");
    assert_eq!((outcome.ended, outcome.calls), (Ended::Waiting, 0));
    assert_eq!(f.runs.load(Ordering::SeqCst), 0, "the engine never ran it");

    let reply = f
        .ids("chat")
        .into_iter()
        .find(|id| id.starts_with("reply:"))
        .unwrap();
    let result = |id: &str, request: &str| {
        let link = session::correlation(&reply, request, "count").unwrap();
        let content =
            MessageContent::new("Counted 3", "tool", Some(link), None, Vec::new()).unwrap();
        let message =
            SessionMessage::new(id, MessageDirection::Incoming, Arc::new(content), 0).unwrap();
        Delivery::new(message, "tool")
    };
    assert!(
        matches!(
            f.engine.deliver("chat", result("elsewhere-0", "c1")),
            Err(Error::Invalid(_))
        ),
        "a result is delivered only as an answer"
    );
    assert!(
        matches!(
            f.engine.answer("chat", "c1", result("elsewhere-1", "c2")),
            Err(Error::Invalid(_))
        ),
        "an answer carries the awaited call's correlation"
    );
    f.engine
        .answer("chat", "c1", result("elsewhere-2", "c1"))
        .unwrap();
    f.script.reply("r2", "Three.", &[]);
    let outcome = f.turn("chat");
    assert_eq!((outcome.ended, outcome.calls), (Ended::Idle, 0));
    assert_eq!(f.runs.load(Ordering::SeqCst), 0);
}

#[test]
fn a_reply_a_host_wrote_goes_to_the_model_as_a_tool_group() {
    let f = fixture(memory());
    f.chat("chat");
    let request = session::ToolRequest::new("x1", "count", "{}").unwrap();
    let content =
        MessageContent::new("Imported", "agent", None, None, vec![request.clone()]).unwrap();
    let imported =
        SessionMessage::new("imported", MessageDirection::Outgoing, Arc::new(content), 0).unwrap();
    let mut body = serde_json::to_value(&imported).unwrap();
    body.as_object_mut().unwrap().remove("position");
    let entry = NewEntry::new(
        "imported",
        kinds::MESSAGE,
        json!({"message": body, "data": null}),
    )
    .with("direction", "outgoing")
    .with("source", "model");
    let mut call = Awaiting::new("x1", "call");
    call.call_id = Some("x1".into());
    call.tool = Some("count".into());
    f.engine.expect("chat", &[call]).unwrap();
    f.engine
        .log()
        .append(
            f.engine.workspace(),
            &[Write {
                conversation: "chat",
                after: None,
                entries: &[entry],
            }],
        )
        .unwrap();
    let link = session::correlation("imported", "x1", "count").unwrap();
    let content = MessageContent::new("Counted", "tool", Some(link), None, Vec::new()).unwrap();
    let result = SessionMessage::new(
        "x1-result",
        MessageDirection::Incoming,
        Arc::new(content),
        0,
    )
    .unwrap();
    f.engine
        .answer("chat", "x1", Delivery::new(result, "tool"))
        .unwrap();
    f.script.reply("r1", "Seen.", &[]);
    f.turn("chat");
    let seen = &f.script.requests()[0];
    assert!(
        seen.iter().any(|item| matches!(
            item,
            ModelItem::Assistant { reply, results }
                if reply.calls.len() == 1 && results.len() == 1
        )),
        "the imported call and its result form one tool group: {seen:?}"
    );
}

#[test]
fn operator_input_steers_a_running_request() {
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
    let outcome = match running.join().unwrap().unwrap() {
        syzygy_runtime_engine::Turned::Ran(outcome) => outcome,
        busy => panic!("{busy:?}"),
    };
    assert_eq!((outcome.ended, outcome.requests), (Ended::Idle, 2));

    let ends: Vec<_> = f
        .engine
        .entries("chat", Window::default())
        .unwrap()
        .into_iter()
        .filter(|entry| entry.kind == kinds::MODEL_END)
        .map(|entry| (entry.body["outcome"].clone(), entry.body["reason"].clone()))
        .collect();
    assert_eq!(
        ends,
        [
            (json!("interrupted"), json!("steered")),
            (json!("completed"), Value::Null)
        ]
    );
    let partial = f.result("chat", "reply:3");
    assert_eq!(partial["interrupted"], true);
    assert!(partial.get("failure").is_none());
    let texts = f.texts("chat");
    assert!(texts.contains(&("reply:3".into(), "Partial answer".into())));

    assert_eq!(
        f.script.closed_before(),
        [0, 1],
        "the steered stream closes before the next request"
    );
    let second = &f.script.requests()[1];
    let seen = texts_of(second);
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert!(seen[0].contains("First question"));
    assert_eq!(
        seen[1],
        "Model output interrupted by operator steering.\nReasoning so far:\n\nPartial answer:\nPartial answer"
    );
    assert!(
        seen[2].contains("another question"),
        "the steering input follows the partial reply"
    );
}

#[test]
fn a_stop_ends_the_running_request_and_nothing_resumes() {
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
    let outcome = running.join().unwrap().unwrap();
    assert!(
        matches!(outcome, syzygy_runtime_engine::Turned::Ran(ref ran) if ran.ended == Ended::Stopped)
    );
    assert_eq!(f.newest("chat", kinds::MODEL_END)["reason"], "stopped");
    assert_eq!(f.result("chat", "reply:3")["stopped"], true);
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
    assert_eq!(f.turn("chat").requests, 0);
}

#[test]
fn stop_and_steering_do_not_wait_for_another_provider_frame() {
    for steer in [false, true] {
        let f = fixture_with(memory(), |settings| {
            settings.poll = Duration::from_millis(10);
            settings.flush = Duration::from_secs(30);
        });
        f.chat("chat");
        let paused = Gate::new();
        f.script.then(vec![
            Step::Text("Working"),
            Step::Gate(Arc::clone(&paused)),
            Step::Complete(reply("late", "Stale", &[("c1", "count", "{}")])),
        ]);
        f.engine.send("chat", "ask", "Go", Value::Null).unwrap();
        let engine = f.engine.clone();
        let (sent, done) = std::sync::mpsc::channel();
        let running = thread::spawn(move || sent.send(engine.turn("chat")).unwrap());
        paused.reached();
        if steer {
            f.script.reply("fresh", "New answer", &[]);
            f.engine
                .send("chat", "steer", "Instead", Value::Null)
                .unwrap();
        } else {
            f.engine
                .control("chat", Control::new(Action::Stop))
                .unwrap();
        }
        let outcome = done.recv_timeout(Duration::from_secs(2));
        paused.open();
        running.join().unwrap();
        let syzygy_runtime_engine::Turned::Ran(turn) = outcome.unwrap().unwrap() else {
            panic!("turn was busy");
        };
        assert_eq!(turn.ended, if steer { Ended::Idle } else { Ended::Stopped });
        assert_eq!(f.script.count(), if steer { 2 } else { 1 });
        assert_eq!(f.result("chat", "reply:3")["interrupted"], true);
        assert_eq!(f.runs.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn a_reply_cut_off_before_any_text_has_no_words_of_its_own() {
    for steer in [false, true] {
        let f = fixture_with(memory(), |settings| {
            settings.poll = Duration::from_millis(10);
        });
        f.chat("chat");
        let gate = Gate::new();
        f.script.then(vec![
            Step::Gate(Arc::clone(&gate)),
            Step::Complete(reply("r1", "Too late", &[])),
        ]);
        // The same words are the model's own when it finishes saying them.
        let note = "Model turn interrupted by new operator input.";
        f.script.reply("r2", note, &[]);
        f.engine.send("chat", "ask", "Go", Value::Null).unwrap();
        let engine = f.engine.clone();
        let (sent, done) = std::sync::mpsc::channel();
        let running = thread::spawn(move || sent.send(engine.turn("chat")).unwrap());
        gate.reached();
        if steer {
            f.engine
                .send("chat", "steer", "Instead", Value::Null)
                .unwrap();
        } else {
            f.engine
                .control("chat", Control::new(Action::Stop))
                .unwrap();
        }
        // The provider stays silent until the turn has moved on without it.
        let outcome = done.recv_timeout(Duration::from_secs(5));
        gate.open();
        running.join().unwrap();
        outcome.unwrap().unwrap();
        let replies: Vec<_> = f
            .engine
            .events("chat", Window::default())
            .unwrap()
            .into_iter()
            .filter_map(|event| match event.fact {
                Fact::Reply(reply) => Some((reply.text().to_owned(), reply.written().to_owned())),
                _ => None,
            })
            .collect();
        assert!(!replies[0].0.is_empty());
        assert_eq!(replies[0].1, "");
        assert_eq!(replies.len(), if steer { 2 } else { 1 });
        assert!(replies[1..].iter().all(|(_, written)| written == note));
    }
}

#[test]
fn a_crashed_request_is_sealed_as_interrupted_and_never_replayed() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.then(vec![Step::Text("Half an ans"), Step::Panic]);
    f.engine
        .send("chat", "input-1", "Question", Value::Null)
        .unwrap();
    let crashed = catch_unwind(AssertUnwindSafe(|| f.engine.turn("chat")));
    assert!(crashed.is_err());
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::InFlight);

    let outcome = f.turn("chat");
    assert!(outcome.recovered);
    assert_eq!((outcome.ended, outcome.requests), (Ended::Idle, 0));
    assert_eq!(f.script.count(), 1, "the request was not repeated");
    let end = f.newest("chat", kinds::MODEL_END);
    assert_eq!(
        (end["outcome"].clone(), end["reason"].clone()),
        (json!("interrupted"), json!("recovered"))
    );
    let partial = f.result("chat", "reply:3");
    assert_eq!(partial["interrupted"], true);
    assert_eq!(partial["failure"]["kind"], "execution_interrupted");
    let texts = f.texts("chat");
    assert!(texts.contains(&("reply:3".into(), "Half an ans".into())));
    assert!(
        texts
            .iter()
            .any(|(id, text)| id.starts_with("notice:interrupted:")
                && text.starts_with("Execution was interrupted."))
    );
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);

    f.script.reply("r2", "Picking up.", &[]);
    f.engine
        .send("chat", "input-2", "Go on", Value::Null)
        .unwrap();
    f.turn("chat");
    let seen = texts_of(&f.script.requests()[1]);
    assert!(
        seen.iter()
            .any(|text| text.starts_with("Model output interrupted by provider failure"))
    );
}

#[test]
fn a_crashed_call_is_answered_as_interrupted_and_the_rest_are_skipped() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.reply(
        "r1",
        "Three steps.",
        &[
            ("c1", "count", "{}"),
            ("c2", "crash", "{}"),
            ("c3", "count", "{}"),
        ],
    );
    f.engine.send("chat", "input-1", "Go", Value::Null).unwrap();
    assert!(catch_unwind(AssertUnwindSafe(|| f.engine.turn("chat"))).is_err());
    assert_eq!(f.runs.load(Ordering::SeqCst), 1);

    let outcome = f.turn("chat");
    assert!(outcome.recovered);
    assert_eq!(
        (outcome.calls, outcome.requests),
        (0, 0),
        "nothing ran again"
    );
    assert_eq!(f.runs.load(Ordering::SeqCst), 1);
    assert_eq!(f.result("chat", "result:c1")["ok"], true);
    let crashed = f.result("chat", "result:c2");
    assert_eq!(crashed["failure"]["kind"], "interrupted");
    assert_eq!(crashed["failure"]["certainty"], "unknown_outcome");
    let skipped = f.result("chat", "result:c3");
    assert_eq!(skipped["failure"]["certainty"], "not_started");
    let answering: Vec<_> = f
        .engine
        .entries("chat", Window::default())
        .unwrap()
        .into_iter()
        .filter(|entry| entry.id.starts_with("result:"))
        .map(|entry| (entry.id, entry.answers, entry.metadata.get("wake").cloned()))
        .collect();
    assert_eq!(
        answering,
        [
            (
                "result:c1".into(),
                Some("call:c1".into()),
                Some("true".into())
            ),
            ("result:c2".into(), Some("call:c2".into()), None),
            ("result:c3".into(), None, None),
        ]
    );
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
}

#[test]
fn a_long_rate_limit_waits_until_the_recorded_deadline_and_resumes_once() {
    use syzygy_runtime_contracts::model::ErrorKind;
    use syzygy_runtime_engine::read::Transcript;

    let f = fixture(memory());
    f.chat("chat");
    let delay = Duration::from_secs(7_784);
    let error = ProviderError::new(
        ErrorKind::Transient {
            retry_after: Some(delay),
        },
        "Rate limited",
    )
    .with_status(429);
    f.script.then(vec![Step::Fail(error)]);
    f.script.reply("resumed", "Back again.", &[]);
    f.engine
        .send("chat", "prompt", "Hello?", Value::Null)
        .unwrap();
    let at = UNIX_EPOCH + Duration::from_millis(f.clock.millis()) + delay;
    let read = || Transcript::new(f.engine.events("chat", Window::default()).unwrap());
    let first = f.turn("chat");
    assert_eq!((first.requests, first.ended), (1, Ended::Scheduled(at)));
    let retry = read().retry.unwrap();
    assert_eq!((retry.at, retry.attempt, retry.later), (at, 1, true));
    assert_eq!(retry.failure.unwrap().status, Some(429));
    f.clock.advance(delay - Duration::from_millis(1));
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Scheduled(at));
    assert_eq!(f.turn("chat").requests, 0);
    f.clock.advance(Duration::from_millis(1));
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Runnable);
    let resumed = f.turn("chat");
    assert_eq!((resumed.requests, resumed.ended), (1, Ended::Idle));
    assert!(read().retry.is_none());
    assert_eq!(f.script.unplayed(), 0);
}

#[test]
fn provider_failures_retry_in_the_turn_then_continue_later() {
    let f = fixture(memory());
    f.chat("chat");
    let unavailable = || ProviderError::transient("overloaded").with_status(503);
    for _ in 0..4 {
        f.script.then(vec![Step::Fail(unavailable())]);
    }
    f.engine
        .send("chat", "input-1", "Hello?", Value::Null)
        .unwrap();
    let start = f.clock.millis();
    let outcome = f.turn("chat");
    assert_eq!(outcome.requests, 4, "one request and three in-turn retries");
    assert_eq!(
        f.clock.millis() - start,
        7_000,
        "the retries waited 1, 2 and 4 seconds"
    );
    let Ended::Scheduled(at) = outcome.ended else {
        panic!("{:?}", outcome.ended);
    };
    let status = f.newest("chat", kinds::STATUS);
    assert_eq!(
        (status["state"].clone(), status["attempt"].clone()),
        (json!("retry"), json!(1))
    );
    assert_eq!(status["at"], f.clock.millis() + 30_000);
    assert_eq!(status["failure"]["status"], 503);
    assert_eq!(Activity::Scheduled(at), f.engine.activity("chat").unwrap());
    let texts = f.texts("chat");
    let notices: Vec<_> = texts
        .iter()
        .filter(|(id, _)| id.starts_with("notice:"))
        .collect();
    assert_eq!(notices.len(), 4);
    assert!(notices[0].1.starts_with("Model provider interrupted generation. Automatically continuing this agent in 1s (recovery 1/3)."));
    assert!(
        notices[3]
            .1
            .starts_with("Automatically continuing this task: overloaded.")
    );

    assert_eq!(
        f.turn("chat").requests,
        0,
        "nothing runs before the continuation is due"
    );
    f.clock.advance(Duration::from_secs(30));
    for _ in 0..4 {
        f.script.then(vec![Step::Fail(unavailable())]);
    }
    f.turn("chat");
    let status = f.newest("chat", kinds::STATUS);
    assert_eq!(
        status["attempt"], 2,
        "a second failed continuation backs off further"
    );
    assert_eq!(status["at"], f.clock.millis() + 60_000);

    f.clock.advance(Duration::from_secs(60));
    f.script.reply("r1", "Back again.", &[]);
    let outcome = f.turn("chat");
    assert_eq!((outcome.ended, outcome.requests), (Ended::Idle, 1));
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
    assert_eq!(f.script.unplayed(), 0);
}

#[test]
fn a_filtered_response_keeps_its_audit_and_waits_for_new_input() {
    let f = fixture(memory());
    f.chat("chat");
    let evidence = json!({"finish_reason": "content_filter", "tool_calls": [{"name": "count"}]});
    let usage = TokenUsage {
        input_tokens: Some(8),
        output_tokens: Some(0),
        ..TokenUsage::default()
    };
    f.script.then(vec![
        Step::Text("Partial"),
        Step::Fail(
            ProviderError::filtered("Generation withheld")
                .with_evidence(evidence.clone())
                .with_usage(Some(usage)),
        ),
    ]);
    f.engine.send("chat", "first", "Go", Value::Null).unwrap();
    let turn = f.turn("chat");
    assert_eq!(
        (turn.ended, turn.requests, turn.calls),
        (Ended::Blocked, 1, 0)
    );
    let end = f.newest("chat", kinds::MODEL_END);
    assert_eq!(end["outcome"], "filtered");
    assert_eq!(end["blocked"], true);
    assert_eq!(end["failure"]["kind"], "provider_filtered");
    assert_eq!(end["failure"]["recoverable"], false);
    assert_eq!(end["usage"], json!({"input_tokens": 8, "output_tokens": 0}));
    assert_eq!(end["evidence"], evidence);
    for key in ["recovery", "continuation", "retry_at"] {
        assert!(end.get(key).is_none(), "unexpected {key}");
    }
    assert_eq!(f.result("chat", "reply:3")["interrupted"], true);
    assert!(
        f.texts("chat")
            .contains(&("reply:3".into(), "Partial".into()))
    );
    f.clock.advance(Duration::from_secs(3600));
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Blocked);
    assert_eq!(f.turn("chat").requests, 0);

    f.script.reply("r2", "A fresh answer.", &[]);
    f.engine
        .send("chat", "second", "New question", Value::Null)
        .unwrap();
    assert_eq!(f.turn("chat").ended, Ended::Idle);
    assert_eq!(f.script.count(), 2);
    assert_eq!(f.runs.load(Ordering::SeqCst), 0);
}

#[test]
fn truncation_retries_a_smaller_step_without_dispatching_partial_calls() {
    let f = fixture(memory());
    f.chat("chat");
    let evidence = json!({"finish_reason":"length", "tool_calls":[{"id":"c1","name":"count"}]});
    let usage = TokenUsage {
        output_tokens: Some(12),
        ..TokenUsage::default()
    };
    f.script.then(vec![
        Step::Reasoning("Plan"),
        Step::Text("First part"),
        Step::Fail(
            ProviderError::truncated("Output limit")
                .with_evidence(evidence.clone())
                .with_usage(Some(usage)),
        ),
    ]);
    let mut complete = reply("r2", "Done.", &[]);
    complete.usage = Some(Box::new(TokenUsage {
        total_tokens: Some(19),
        ..TokenUsage::default()
    }));
    f.script.then(vec![Step::Complete(complete)]);
    f.engine.send("chat", "first", "Go", Value::Null).unwrap();
    let turn = f.turn("chat");
    assert_eq!((turn.ended, turn.requests, turn.calls), (Ended::Idle, 2, 0));
    let ends = f
        .engine
        .entries(
            "chat",
            Window {
                kinds: &[kinds::MODEL_END],
                ..Window::default()
            },
        )
        .unwrap();
    assert_eq!(ends.len(), 2);
    assert_eq!(ends[0].metadata["outcome"], "truncated");
    assert_eq!(ends[0].body["outcome"], "truncated");
    assert_eq!(ends[0].body["usage"], json!({"output_tokens":12}));
    assert_eq!(ends[0].body["evidence"], evidence);
    assert_eq!(ends[0].body["failure"]["kind"], "provider_truncated");
    assert_eq!(ends[0].body["failure"]["recoverable"], true);
    assert_eq!(ends[0].body["recovery"], 1);
    assert_eq!(ends[1].body["outcome"], "completed");
    assert_eq!(ends[1].body["usage"], json!({"total_tokens":19}));
    let history = &f.script.requests()[1];
    assert!(matches!(&history[1], ModelItem::Assistant { reply, .. }
        if reply.text.contains("First part") && reply.text.contains("Plan")
            && reply.calls.is_empty() && reply.replay.is_null()));
    assert!(
        texts_of(history)
            .iter()
            .any(|text| text.contains("output limit"))
    );
    assert_eq!(f.runs.load(Ordering::SeqCst), 0);
}

#[test]
fn a_truncated_last_request_schedules_a_smaller_continuation() {
    let f = fixture_with(memory(), |settings| settings.max_iterations = 1);
    f.chat("chat");
    f.script
        .then(vec![Step::Fail(ProviderError::truncated("Output limit"))]);
    f.engine.send("chat", "first", "Go", Value::Null).unwrap();
    assert!(matches!(f.turn("chat").ended, Ended::Scheduled(_)));
    let end = f.newest("chat", kinds::MODEL_END);
    assert_eq!(end["outcome"], "truncated");
    assert_eq!(end["continuation"], 1);
    assert_eq!(f.turn("chat").requests, 0);
    f.clock.advance(Duration::from_secs(30));
    f.script.reply("r2", "Done.", &[]);
    assert_eq!(f.turn("chat").ended, Ended::Idle);
    assert!(
        texts_of(&f.script.requests()[1])
            .iter()
            .any(|text| text.contains("output limit"))
    );
}

#[test]
fn a_retry_cut_off_by_a_dead_worker_waits_for_its_time() {
    let log = memory();
    let f = fixture(Arc::clone(&log));
    f.chat("chat");
    f.engine
        .send("chat", "input-1", "Hello", Value::Null)
        .unwrap();
    // What a worker leaves when it dies while waiting to retry a request.
    let retry_at = f.clock.millis() + 4_000;
    let start = NewEntry::new(
        "model:3",
        kinds::MODEL,
        json!({"invocation": "3", "through": 2, "snapshot": "sha256:0","binding":{"provider":"test-profile","account":"test-connection","model_id":"test-profile"}, "profile": "test-profile"}),
    );
    let end = NewEntry::new(
        "model:3:end",
        kinds::MODEL_END,
        json!({"invocation": "3", "outcome": "failed", "recovery": 1, "retry_at": retry_at}),
    )
    .answering("model:3");
    let write = Write {
        conversation: "chat",
        after: Some(2),
        entries: &[start, end],
    };
    log.append("tests", &[write]).unwrap();
    assert_eq!(
        f.engine.activity("chat").unwrap(),
        Activity::Scheduled(UNIX_EPOCH + Duration::from_millis(retry_at))
    );
    assert!(matches!(f.turn("chat").ended, Ended::Scheduled(_)));
    f.clock.advance(Duration::from_secs(4));
    f.script.reply("r1", "Here now.", &[]);
    assert_eq!(f.turn("chat").requests, 1);
}

#[test]
fn a_client_error_blocks_until_new_input_and_tells_the_supervisor() {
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
    let outcome = f.turn("child");
    assert_eq!(
        (outcome.ended, outcome.requests),
        (Ended::Blocked, 1),
        "client errors are not retried"
    );
    let status = f.newest("child", kinds::STATUS);
    assert_eq!(
        (status["state"].clone(), status["position"].clone()),
        (json!("blocked"), json!(3))
    );
    assert_eq!(f.engine.activity("child").unwrap(), Activity::Blocked);
    let texts = f.texts("child");
    assert!(texts.iter().any(|(_, text)| text
        == "Reply interrupted: context too long. The provider rejected the request as a client error \
        (provider_rejected, HTTP 400), which automatic retry cannot fix, so this conversation is blocked \
        and will not continue automatically. It resumes when a new message arrives."));
    let told = f.texts("chat");
    assert_eq!(told.len(), 1);
    assert_eq!(
        told[0].1,
        "Child researcher (child) is blocked: the provider rejected its model request as a client \
        error (provider_rejected, HTTP 400): context too long. It resumes when it receives a new message."
    );
    assert_eq!(
        f.result("chat", &told[0].0)["childBlocked"]["sub_agent_id"],
        "child"
    );
    assert_eq!(
        f.engine.activity("chat").unwrap(),
        Activity::Runnable,
        "the notice wakes the supervisor"
    );

    assert_eq!(
        f.turn("child").requests,
        0,
        "a blocked conversation makes no request"
    );
    f.clock.advance(Duration::from_secs(3_600));
    assert_eq!(
        f.turn("child").requests,
        0,
        "time alone does not unblock it"
    );
    f.script.reply("r1", "Shorter now.", &[]);
    f.engine
        .deliver(
            "child",
            incoming("redirect", "Use only the first page.", "parent"),
        )
        .unwrap();
    let outcome = f.turn("child");
    assert_eq!((outcome.ended, outcome.requests), (Ended::Idle, 1));
}

#[test]
fn a_provider_fault_fails_the_turn_and_blocks_until_new_input() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.then(vec![
        Step::Reasoning("Thinking"),
        Step::Fail(ProviderError::fault("decoder broke")),
    ]);
    f.engine
        .send("chat", "input-1", "Question", Value::Null)
        .unwrap();
    match f.engine.turn("chat") {
        Err(Error::Host(message)) => assert_eq!(message, "decoder broke"),
        other => panic!("a fault fails the turn, not {other:?}"),
    }
    assert_eq!(f.script.count(), 1, "a fault is never retried in the turn");
    let failure = json!({
        "kind": "runtime_fault",
        "message": "decoder broke",
        "certainty": "unknown_outcome",
        "retry_safe": false,
    });
    let end = f.newest("chat", kinds::MODEL_END);
    assert_eq!(
        (end["outcome"].clone(), end["failure"].clone()),
        (json!("failed"), failure.clone())
    );
    assert!(end.get("retry_at").is_none() && end.get("continuation").is_none());
    let notice = f.result("chat", "notice:status:1");
    assert_eq!(
        notice,
        json!({"failure": failure}).as_object().unwrap().clone()
    );
    assert!(f.texts("chat").contains(&(
        "notice:status:1".into(),
        "Reply interrupted: decoder broke".into()
    )));
    assert_eq!(f.result("chat", "reply:3")["reasoning"], "Thinking");
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Blocked);
    f.clock.advance(Duration::from_secs(3_600));
    assert_eq!(f.turn("chat").requests, 0, "time alone does not resume it");

    f.script.reply("r1", "Fixed.", &[]);
    f.engine
        .send("chat", "input-2", "Try again", Value::Null)
        .unwrap();
    let outcome = f.turn("chat");
    assert_eq!((outcome.ended, outcome.requests), (Ended::Idle, 1));
}

#[test]
fn continuations_tell_the_supervisor_at_the_first_attempt() {
    let f = fixture(memory());
    f.chat("chat");
    let child = NewConversation {
        messages: vec![incoming("assignment", "Check the build.", "parent")],
        ..NewConversation::child(
            "child",
            Kind::Agent,
            "chat",
            json!(syzygy_runtime_engine::Agent {
                ..syzygy_runtime_engine::Agent::new(
                    "builder",
                    syzygy_runtime_engine::InputKind::Conversation
                )
            }),
        )
    };
    f.engine.create(child).unwrap();
    for _ in 0..4 {
        f.script.then(vec![Step::Fail(ProviderError::disconnected(
            "connection reset",
        ))]);
    }
    assert!(matches!(f.turn("child").ended, Ended::Scheduled(_)));
    let told = f.texts("chat");
    assert_eq!(told.len(), 1);
    assert_eq!(
        told[0].1,
        "Child child encountered a technical interruption and is automatically continuing."
    );
    let notice = f.result("chat", &told[0].0);
    assert_eq!(
        notice["childRecovery"]["failure"]["kind"],
        "provider_unreachable"
    );
}

#[test]
fn delivery_is_idempotent_by_message_id() {
    let f = fixture(memory());
    f.chat("chat");
    let first = f
        .engine
        .send("chat", "input-1", "Hello", json!({"client": "a"}))
        .unwrap();
    let again = f
        .engine
        .send("chat", "input-1", "Hello", json!({"client": "a"}))
        .unwrap();
    assert_eq!((first.position, first.new), (again.position, !again.new));
    assert!(matches!(
        f.engine
            .send("chat", "input-1", "Changed", json!({"client": "a"})),
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        f.engine
            .send("chat", "input-1", "Hello", json!({"client": "b"})),
        Err(Error::Conflict(_))
    ));
    let delivered = f
        .engine
        .deliver(
            "chat",
            incoming("note-1", "For the record.", "agent").quiet(),
        )
        .unwrap();
    assert_eq!(
        f.engine
            .deliver(
                "chat",
                incoming("note-1", "For the record.", "agent").quiet()
            )
            .unwrap()
            .position,
        delivered.position
    );
    assert!(matches!(
        f.engine
            .deliver("chat", incoming("reply:9", "Spoofed.", "agent")),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        f.engine.send("missing", "input-1", "Hello", Value::Null),
        Err(Error::NotFound(_))
    ));

    let messages = f.engine.messages("chat", Window::default()).unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].data, json!({"client": "a"}));
    assert_eq!(
        (
            messages[0].position(),
            messages[0].wake,
            messages[0].source.as_str()
        ),
        (2, true, "operator")
    );
    assert_eq!((messages[1].position(), messages[1].wake), (3, false));
    let after = f
        .engine
        .messages(
            "chat",
            Window {
                after: Some(2),
                ..Window::default()
            },
        )
        .unwrap();
    assert_eq!(after.len(), 1);
    let before = f
        .engine
        .messages(
            "chat",
            Window {
                before: Some(3),
                ..Window::default()
            },
        )
        .unwrap();
    assert_eq!(before[0].id(), "input-1");
}

#[test]
fn three_identical_schema_failures_end_the_turn_with_a_continuation() {
    let f = fixture(memory());
    f.chat("chat");
    for n in 1..=3 {
        let call = format!("c{n}");
        f.script.then(vec![Step::Complete(reply(
            &format!("r{n}"),
            "Trying.",
            &[(&call, "echo", r#"{"text": 1}"#)],
        ))]);
    }
    f.engine
        .send("chat", "input-1", "Echo something", Value::Null)
        .unwrap();
    let outcome = f.turn("chat");
    assert_eq!(outcome.requests, 3);
    assert!(matches!(outcome.ended, Ended::Scheduled(_)));
    let status = f.newest("chat", kinds::STATUS);
    assert_eq!(status["failure"]["kind"], "tool_schema_loop");
    assert_eq!(status["failure"]["tools"], json!(["echo"]));
}

#[test]
fn a_terminal_result_or_a_cancel_skips_the_remaining_calls() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.reply(
        "r1",
        "Finishing.",
        &[
            ("c1", "count", "{}"),
            ("c2", "finish", "{}"),
            ("c3", "count", "{}"),
        ],
    );
    f.engine
        .send("chat", "input-1", "Wrap up", Value::Null)
        .unwrap();
    let outcome = f.turn("chat");
    assert_eq!(outcome.ended, Ended::Completed);
    assert_eq!(f.runs.load(Ordering::SeqCst), 1);
    assert_eq!(f.result("chat", "result:c2")["terminal"], true);
    assert_eq!(f.result("chat", "result:c3")["failure"]["kind"], "skipped");
    let ids = f.ids("chat");
    let terminal = ids.iter().position(|id| id == "result:c2").unwrap();
    assert_eq!(
        ids[terminal + 1],
        "result:c3",
        "the rest is skipped in the same append"
    );
    assert_eq!(
        f.engine.activity("chat").unwrap(),
        Activity::Idle,
        "no result of a batch a terminal result ended wakes the conversation"
    );

    f.chat("other");
    f.script.reply(
        "r2",
        "Cancelling.",
        &[("c4", "cancel", "{}"), ("c5", "count", "{}")],
    );
    f.engine
        .send("other", "input-1", "Stop everything", Value::Null)
        .unwrap();
    assert_eq!(f.turn("other").ended, Ended::Cancelled);
    assert_eq!(
        f.result("other", "result:c5")["failure"]["kind"],
        "cancelled"
    );
    assert_eq!(f.engine.activity("other").unwrap(), Activity::Cancelled);
    assert_eq!(f.runs.load(Ordering::SeqCst), 1);
}

#[test]
fn a_stop_during_a_tool_call_ends_the_batch_and_its_results_wake_nothing() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.reply(
        "r1",
        "Working.",
        &[("c1", "stop", "{}"), ("c2", "count", "{}")],
    );
    f.engine.send("chat", "input-1", "Go", Value::Null).unwrap();
    assert_eq!(f.turn("chat").ended, Ended::Stopped);
    assert_eq!(f.result("chat", "result:c2")["failure"]["kind"], "stopped");
    assert_eq!(f.runs.load(Ordering::SeqCst), 0);

    f.chat("last");
    f.script.reply("r2", "Working.", &[("c3", "stop", "{}")]);
    f.engine.send("last", "input-1", "Go", Value::Null).unwrap();
    assert_eq!(
        f.turn("last").ended,
        Ended::Stopped,
        "a stop during the last call ends the turn"
    );
    assert_eq!(
        f.engine.activity("last").unwrap(),
        Activity::Idle,
        "its result wakes nothing"
    );
    assert_eq!(f.turn("last").requests, 0);
    assert_eq!(f.script.count(), 2);
}

#[test]
fn a_turn_whose_conversation_is_removed_fails_instead_of_spinning() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.reply("r1", "Removing.", &[("c1", "vanish", "{}")]);
    f.engine.send("chat", "input-1", "Go", Value::Null).unwrap();
    assert!(matches!(f.engine.turn("chat"), Err(Error::NotFound(_))));
}

#[test]
fn a_turn_stops_writing_once_another_worker_writes_as_a_turn() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.reply(
        "r1",
        "Racing.",
        &[("c1", "usurp", "{}"), ("c2", "count", "{}")],
    );
    f.engine.send("chat", "input-1", "Go", Value::Null).unwrap();
    assert!(matches!(f.engine.turn("chat"), Err(Error::Lost)));
    assert_eq!(
        f.runs.load(Ordering::SeqCst),
        0,
        "nothing ran after the turn was lost"
    );
    assert!(!f.ids("chat").contains(&"result:c1".to_owned()));
}

#[test]
fn input_that_lands_during_a_failing_request_resumes_a_block_at_once() {
    let f = fixture(memory());
    f.chat("chat");
    let gate = Gate::new();
    f.script.then(vec![
        Step::Text("Par"),
        Step::Gate(Arc::clone(&gate)),
        Step::Fail(ProviderError::rejected("bad request").with_status(400)),
    ]);
    f.script.reply("r2", "Answering the new message.", &[]);
    f.engine
        .send("chat", "input-1", "First", Value::Null)
        .unwrap();
    let engine = f.engine.clone();
    let running = thread::spawn(move || engine.turn("chat"));
    gate.reached();
    f.engine
        .send("chat", "input-2", "Second", Value::Null)
        .unwrap();
    gate.open();
    let outcome = match running.join().unwrap().unwrap() {
        syzygy_runtime_engine::Turned::Ran(outcome) => outcome,
        busy => panic!("{busy:?}"),
    };
    assert_eq!((outcome.ended, outcome.requests), (Ended::Idle, 2));
    let status = f.newest("chat", kinds::STATUS);
    assert_eq!(
        (status["state"].clone(), status["position"].clone()),
        (json!("blocked"), json!(2))
    );
    let seen = texts_of(&f.script.requests()[1]);
    assert!(seen.iter().any(|text| text.contains("Second")));
    assert!(
        seen.iter()
            .any(|text| text.starts_with("Model output interrupted by provider failure"))
    );
}

#[test]
fn an_answer_that_arrives_before_its_handle_is_recorded_waits_for_it() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.reply("r1", "Submitting.", &[("c1", "fast", "{}")]);
    f.script.reply("r2", "Submitted.", &[]);
    f.script.reply("r3", "Got the result.", &[]);
    f.engine.send("chat", "input-1", "Go", Value::Null).unwrap();
    f.turn("chat");
    let answered = support::lock(&f.answers)
        .pop()
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
    assert!(answered.new);
    for _ in 0..3 {
        if f.engine.activity("chat").unwrap() == Activity::Idle {
            break;
        }
        f.turn("chat");
    }
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
    let messages = f.engine.messages("chat", Window::default()).unwrap();
    let result = messages
        .iter()
        .find(|stored| stored.id() == "fast-result")
        .unwrap();
    assert_eq!(result.answers.as_deref(), Some("pending:job-c1"));
    let last = f.script.requests().pop().unwrap();
    assert!(
        texts_of(&last)
            .iter()
            .any(|text| text.contains("Fast result."))
    );
}

#[test]
fn the_iteration_limit_yields_with_work_still_ready() {
    use syzygy_runtime_engine::{Worker, WorkerOptions};

    let f = fixture_with(memory(), |settings| settings.max_iterations = 2);
    f.chat("chat");
    for n in 1..=3 {
        let call = format!("c{n}");
        f.script.then(vec![Step::Complete(reply(
            &format!("r{n}"),
            "Again.",
            &[(&call, "echo", r#"{"text":"x"}"#)],
        ))]);
    }
    f.engine
        .send("chat", "input-1", "Loop", Value::Null)
        .unwrap();
    let mut worker = Worker::new(f.engine.clone(), WorkerOptions::default()).unwrap();
    let mut run_ready = || {
        let mut ran = worker.step(Duration::ZERO).unwrap();
        assert_eq!(ran.len(), 1);
        ran.pop().unwrap().result.unwrap()
    };
    let outcome = run_ready();
    assert_eq!((outcome.ended, outcome.requests), (Ended::Yielded, 2));
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Runnable);
    assert!(
        !f.texts("chat")
            .iter()
            .any(|(_, text)| text.contains("Execution slice finished"))
    );
    f.script
        .then(vec![Step::Complete(reply("final", "Done.", &[]))]);
    let next = run_ready();
    assert_eq!((next.ended, next.requests, next.calls), (Ended::Idle, 2, 1));
}

#[test]
fn chats_keep_their_newest_attributes_and_deletion_removes_the_tree() {
    let f = fixture(memory());
    let mut attributes = Map::new();
    attributes.insert("title".into(), json!("Notes"));
    assert!(
        f.engine
            .create_chat("chat", Metadata::new(), attributes.clone())
            .unwrap()
    );
    assert!(
        !f.engine
            .create_chat("chat", Metadata::new(), attributes)
            .unwrap(),
        "creating again joins"
    );
    let mut changes = Map::new();
    changes.insert("archived".into(), json!(true));
    f.engine.update_chat("chat", changes).unwrap();
    let mut changes = Map::new();
    changes.insert("title".into(), Value::Null);
    f.engine.update_chat("chat", changes).unwrap();
    let chats = f.engine.chats().unwrap();
    assert_eq!(chats.len(), 1);
    assert_eq!(
        Value::Object(chats[0].attributes.clone()),
        json!({"archived": true})
    );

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
    f.engine
        .create(NewConversation::child(
            "run",
            Kind::Workflow,
            "child",
            json!({"definition": "review"}),
        ))
        .unwrap();
    assert_eq!(f.engine.tree("chat").unwrap(), ["chat", "child", "run"]);
    let busy = f.engine.log().hold("turn:tests:child").unwrap().unwrap();
    assert!(matches!(f.engine.delete("chat"), Err(Error::Conflict(_))));
    assert_eq!(f.engine.tree("chat").unwrap(), ["chat", "child", "run"]);
    drop(busy);
    assert!(matches!(
        f.engine.create(NewConversation::child(
            "orphan",
            Kind::Agent,
            "missing",
            json!({})
        )),
        Err(Error::NotFound(_))
    ));
    f.engine.delete("chat").unwrap();
    for id in ["chat", "child", "run"] {
        assert!(matches!(f.engine.conversation(id), Err(Error::NotFound(_))));
    }
    assert!(f.engine.chats().unwrap().is_empty());
}

#[test]
fn the_model_sees_a_failed_partial_reply_as_evidence() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.then(vec![
        Step::Reasoning("Planning"),
        Step::Text("Part"),
        Step::Fail(ProviderError::rejected("bad request").with_status(400)),
    ]);
    f.engine.send("chat", "input-1", "Go", Value::Null).unwrap();
    assert_eq!(f.turn("chat").ended, Ended::Blocked);
    f.script
        .reply("r2", "Better.", &[("c1", "echo", r#"{"text":"x"}"#)]);
    f.script.reply("r3", "Done.", &[]);
    f.engine
        .send("chat", "input-2", "Try again", Value::Null)
        .unwrap();
    f.turn("chat");
    let seen = texts_of(&f.script.requests()[1]);
    assert_eq!(
        seen[1],
        "Model output interrupted by provider failure; partial evidence only.\nReasoning so far:\nPlanning\nPartial answer:\nPart"
    );
    let third = &f.script.requests()[2];
    assert!(matches!(&third[4], ModelItem::Assistant { results, .. } if results.len() == 1));
}

#[test]
fn a_stop_just_before_a_stream_fails_ends_the_request() {
    let f = fixture(memory());
    f.chat("chat");
    let gate = Gate::new();
    f.script.then(vec![
        Step::Text("Working"),
        Step::Gate(Arc::clone(&gate)),
        Step::Fail(ProviderError::transient("connection reset")),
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
    let outcome = running.join().unwrap().unwrap();
    assert!(
        matches!(outcome, syzygy_runtime_engine::Turned::Ran(ref ran) if ran.ended == Ended::Stopped),
        "{outcome:?}"
    );
    let end = f.newest("chat", kinds::MODEL_END);
    assert_eq!(
        (end["outcome"].clone(), end["reason"].clone()),
        (json!("interrupted"), json!("stopped"))
    );
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
    f.clock.advance(Duration::from_secs(600));
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
    assert_eq!(f.turn("chat").requests, 0);
    assert_eq!(f.script.count(), 1, "the failed request was not retried");
}

#[test]
fn a_failure_recorded_after_a_stop_is_not_retried() {
    let f = fixture(memory());
    f.chat("chat");
    f.engine
        .send("chat", "input-1", "Question", Value::Null)
        .unwrap();
    let append = |entry: NewEntry| {
        let write = Write {
            conversation: "chat",
            after: None,
            entries: &[entry],
        };
        f.engine.log().append("tests", &[write]).unwrap();
    };
    // The request started, a stop landed, and only then did its failure,
    // with a retry time, reach the log.
    append(NewEntry::new(
        "model:3",
        kinds::MODEL,
        json!({"invocation": "3", "through": 2, "snapshot": "sha256:0","binding":{"provider":"test-profile","account":"test-connection","model_id":"test-profile"}, "profile": "test-profile"}),
    ));
    f.engine
        .control("chat", Control::new(Action::Stop))
        .unwrap();
    let failure = json!({"kind": "provider_unreachable", "message": "reset", "recoverable": true});
    let retry_at = f.clock.millis() + 1_000;
    append(
        NewEntry::new(
            "model:3:end",
            kinds::MODEL_END,
            json!({"invocation": "3", "outcome": "failed", "failure": failure, "retry_at": retry_at, "recovery": 1}),
        )
        .answering("model:3"),
    );
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
    f.clock.advance(Duration::from_secs(5));
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
    assert_eq!(f.turn("chat").requests, 0);
}

#[test]
fn the_host_sees_each_reply_stream_live() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.then(vec![
        Step::Reasoning("Thinking."),
        Step::Text("Hel"),
        Step::Text("lo"),
        Step::Complete(reply("r1", "Hello", &[])),
    ]);
    // A reply that streams no text reaches the host whole.
    f.script
        .then(vec![Step::Complete(reply("r2", "Whole at once.", &[]))]);
    f.engine.send("chat", "input-1", "Hi", Value::Null).unwrap();
    f.turn("chat");
    f.engine
        .send("chat", "input-2", "Again", Value::Null)
        .unwrap();
    f.turn("chat");

    let starts: Vec<String> = f
        .engine
        .entries(
            "chat",
            Window {
                kinds: &[kinds::MODEL],
                ..Window::default()
            },
        )
        .unwrap()
        .into_iter()
        .map(|entry| entry.body["invocation"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(starts.len(), 2);
    let seen: Vec<(String, String, OutputChannel, String)> = lock(&f.outputs)
        .iter()
        .map(|(conversation, invocation, delta)| {
            (
                conversation.clone(),
                invocation.clone(),
                delta.channel,
                delta.text.clone(),
            )
        })
        .collect();
    let at = |invocation: &String, channel, text: &str| {
        (
            "chat".to_owned(),
            invocation.clone(),
            channel,
            text.to_owned(),
        )
    };
    assert_eq!(
        seen,
        [
            at(&starts[0], OutputChannel::Reasoning, "Thinking."),
            at(&starts[0], OutputChannel::Text, "Hel"),
            at(&starts[0], OutputChannel::Text, "lo"),
            at(&starts[1], OutputChannel::Text, "Whole at once."),
        ]
    );
}

#[test]
fn hosts_read_entries_by_kind_and_name_them_by_the_engines_ids() {
    let f = fixture(memory());
    f.chat("chat");
    f.script
        .reply("r1", "Echoing.", &[("c1", "echo", r#"{"text":"x"}"#)]);
    f.script.reply("r2", "Done.", &[]);
    f.engine.send("chat", "input-1", "Go", Value::Null).unwrap();
    f.turn("chat");

    let only = |kinds: &[&str]| -> Vec<(u64, String)> {
        f.engine
            .entries(
                "chat",
                Window {
                    kinds,
                    ..Window::default()
                },
            )
            .unwrap()
            .into_iter()
            .map(|entry| (entry.position, entry.id))
            .collect()
    };
    let starts = only(&[kinds::MODEL]);
    assert_eq!(starts.len(), 2);
    for (position, id) in &starts {
        let invocation = ids::invocation(*position);
        assert_eq!(id, &ids::model(&invocation));
        assert_eq!(ids::invocation_position(&invocation), Some(*position));
        let reply = f.result("chat", &ids::reply(&invocation));
        assert_eq!(reply["invocation"], json!(invocation));
    }
    let ends = only(&[kinds::MODEL_END]);
    let names: Vec<&str> = ends.iter().map(|(_, id)| id.as_str()).collect();
    let expected: Vec<String> = starts
        .iter()
        .map(|(position, _)| ids::model_end(&ids::invocation(*position)))
        .collect();
    assert_eq!(names, expected);
    let calls = only(&[kinds::CALL, kinds::STATUS]);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, ids::call("c1"));
    assert_eq!(f.result("chat", &ids::result("c1"))["ok"], true);
    let newest = f
        .engine
        .entries(
            "chat",
            Window {
                kinds: &[kinds::MESSAGE],
                newest_first: true,
                limit: Some(1),
                ..Window::default()
            },
        )
        .unwrap();
    assert_eq!(newest[0].id, ids::reply(&ids::invocation(starts[1].0)));
}

#[test]
fn a_tool_spec_chooses_whether_the_schema_is_strict() {
    let parameters = json!({
        "type": "object",
        "properties": {"text": {"type": "string"}},
        "required": ["text"],
        "additionalProperties": false,
    });
    let spec = |name: &str, strict| ToolSpec {
        name: name.into(),
        description: "A tool.".into(),
        parameters: parameters.clone(),
        operation: Operation::Read,
        strict,
    };
    let noop = |_: &ToolContext, _: &Map<String, Value>| Ok(ToolOutcome::ok("ok"));
    let mut tools = ToolSet::new("test", "Tools for tests.");
    tools.add(spec("exact", true), noop).unwrap();
    tools.add(spec("loose", false), noop).unwrap();
    let advertised = tools.advertised();
    let strict: Vec<(String, bool)> = advertised[0]
        .tools
        .iter()
        .map(|tool| match tool {
            Tool::Function(function) => (function.name.clone(), function.strict),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        strict,
        [("exact".to_owned(), true), ("loose".to_owned(), false)]
    );
}

#[test]
fn output_becomes_durable_while_the_provider_is_idle() {
    let f = fixture_with(memory(), |settings| {
        settings.flush = Duration::from_millis(20);
    });
    f.chat("chat");
    let gate = Gate::new();
    f.script.then(vec![
        Step::Text("First"),
        Step::Text(" and second"),
        Step::Gate(Arc::clone(&gate)),
        Step::Text(" and third"),
        Step::Complete(reply("r1", "First and second and third", &[])),
    ]);
    f.engine.send("chat", "input-1", "Go", Value::Null).unwrap();
    let engine = f.engine.clone();
    let running = thread::spawn(move || engine.turn("chat"));
    gate.reached();
    // The provider holds the stream open; what arrived becomes durable.
    let durable = || -> String {
        f.engine
            .entries(
                "chat",
                Window {
                    kinds: &[kinds::OUTPUT],
                    ..Window::default()
                },
            )
            .unwrap()
            .iter()
            .map(|entry| entry.body["text"].as_str().unwrap().to_owned())
            .collect()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while durable() != "First and second" {
        assert!(std::time::Instant::now() < deadline, "{:?}", durable());
        thread::sleep(Duration::from_millis(5));
    }
    gate.open();
    let outcome = running.join().unwrap().unwrap();
    assert!(
        matches!(outcome, syzygy_runtime_engine::Turned::Ran(ref ran) if ran.requests == 1),
        "{outcome:?}"
    );
    let texts = f.texts("chat");
    assert!(texts.contains(&("reply:3".into(), "First and second and third".into())));
}

#[test]
fn failed_and_skipped_calls_say_nothing_beyond_their_failure() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.reply(
        "r1",
        "Trying.",
        &[
            ("c1", "missing", "{}"),
            ("c2", "finish", "{}"),
            ("c3", "count", "{}"),
        ],
    );
    f.engine
        .send("chat", "input-1", "Try", Value::Null)
        .unwrap();
    assert_eq!(f.turn("chat").ended, Ended::Completed);
    let texts = f.texts("chat");
    for (call, kind, message) in [
        ("c1", "unknown_tool", "unknown tool: missing"),
        (
            "c3",
            "skipped",
            "tool call skipped after terminal completion",
        ),
    ] {
        let id = format!("result:{call}");
        assert!(texts.contains(&(id.clone(), String::new())), "{texts:?}");
        let failure = &f.result("chat", &id)["failure"];
        assert_eq!(
            (failure["kind"].clone(), failure["message"].clone()),
            (json!(kind), json!(message))
        );
    }
}

/// The notice a continuation leaves for a failure with this message.
fn continuation_notice(message: &str) -> String {
    format!(
        "Automatically continuing this task: {}.",
        message.trim_end_matches('.')
    )
}

fn turn_now(f: &support::Fixture, conversation: &str) -> syzygy_runtime_engine::TurnOutcome {
    match f.engine.turn_now(conversation).unwrap() {
        syzygy_runtime_engine::Turned::Ran(outcome) => outcome,
        busy => panic!("{busy:?}"),
    }
}

#[test]
fn a_tool_catalog_that_cannot_be_read_now_continues_later() {
    let f = fixture(memory());
    f.chat("chat");
    let unreachable = json!({"kind": "transport", "message": "catalog TLS failed"});
    lock(&f.catalog).push_back(Some(unreachable.clone()));
    f.engine
        .send("chat", "input-1", "Check", Value::Null)
        .unwrap();
    let outcome = f.turn("chat");
    assert_eq!(outcome.requests, 0, "no request goes without the tools");
    let Ended::Scheduled(at) = outcome.ended else {
        panic!("{:?}", outcome.ended);
    };
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Scheduled(at));
    let status = f.newest("chat", kinds::STATUS);
    assert_eq!(status["state"], "retry");
    assert_eq!(
        status["failure"], unreachable,
        "the host's failure, as it gave it"
    );
    assert_eq!(f.result("chat", "notice:status:1")["failure"], unreachable);
    assert!(f.texts("chat").contains(&(
        "notice:status:1".into(),
        continuation_notice("catalog TLS failed")
    )));

    f.clock.advance(Duration::from_secs(30));
    f.script.reply("r1", "Checked.", &[]);
    let outcome = f.turn("chat");
    assert_eq!((outcome.requests, outcome.ended), (1, Ended::Idle));

    // The calls of a reply a host wrote ask for the tools: a batch the
    // catalog cannot supply waits, unclaimed, for its continuation.
    let request = session::ToolRequest::new("x1", "count", "{}").unwrap();
    let content = MessageContent::new(
        "Counting",
        "agent",
        None,
        Some(serde_json::Map::from_iter([(
            "invocation".into(),
            f.newest("chat", kinds::MODEL)["invocation"].clone(),
        )])),
        vec![request],
    )
    .unwrap();
    let written =
        SessionMessage::new("written", MessageDirection::Outgoing, Arc::new(content), 0).unwrap();
    let mut body = serde_json::to_value(&written).unwrap();
    body.as_object_mut().unwrap().remove("position");
    let entry = NewEntry::new(
        "written",
        kinds::MESSAGE,
        json!({"message": body, "data": null}),
    )
    .with("direction", "outgoing")
    .with("source", "model");
    let write = Write {
        conversation: "chat",
        after: None,
        entries: &[entry],
    };
    f.engine
        .log()
        .append(f.engine.workspace(), &[write])
        .unwrap();
    lock(&f.catalog).push_back(Some(unreachable));
    let outcome = f.turn("chat");
    assert!(matches!(outcome.ended, Ended::Scheduled(_)), "{outcome:?}");
    assert_eq!((outcome.requests, outcome.calls), (0, 0));
    assert!(!f.ids("chat").contains(&"call:x1".to_owned()));
    assert_eq!(f.turn("chat").calls, 0, "nothing runs before it is due");

    // A turn asked to go now runs the held batch at once.
    f.script.reply("r2", "Counted.", &[]);
    let outcome = turn_now(&f, "chat");
    assert_eq!((outcome.calls, outcome.requests), (1, 1));
    assert_eq!(f.runs.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.ended, Ended::Idle);
}

#[test]
fn an_agent_a_turn_worked_on_is_running_even_before_its_first_request() {
    let f = fixture(memory());
    f.chat("chat");
    let child = NewConversation {
        messages: vec![incoming("assignment", "Check the build.", "parent")],
        ..NewConversation::child(
            "child",
            Kind::Agent,
            "chat",
            json!(syzygy_runtime_engine::Agent {
                ..syzygy_runtime_engine::Agent::new(
                    "builder",
                    syzygy_runtime_engine::InputKind::Conversation
                )
            }),
        )
    };
    f.engine.create(child).unwrap();
    let status = || f.engine.agent("child").unwrap().status;
    assert_eq!(status(), syzygy_runtime_engine::Lifecycle::Pending);
    lock(&f.catalog).push_back(Some(json!({"kind": "transport", "message": "down"})));
    assert!(matches!(f.turn("child").ended, Ended::Scheduled(_)));
    assert_eq!(status(), syzygy_runtime_engine::Lifecycle::Running);
    assert!(
        f.ids("chat")
            .contains(&"report:recovery:child:status:1".to_owned()),
        "its supervisor hears of the interruption"
    );
}

#[test]
fn a_replys_calls_run_with_the_tools_its_request_offered() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.reply("r1", "Counting.", &[("c1", "count", "{}")]);
    // The host answers the first ask; it could not answer another.
    let unreachable = json!({"kind": "transport", "message": "catalog TLS failed"});
    lock(&f.catalog).extend([None, Some(unreachable)]);
    f.engine
        .send("chat", "input-1", "Count", Value::Null)
        .unwrap();
    let outcome = f.turn("chat");
    assert_eq!(
        (outcome.requests, outcome.calls),
        (1, 1),
        "the batch ran without asking the host again"
    );
    assert_eq!(f.runs.load(Ordering::SeqCst), 1);
    assert!(
        matches!(outcome.ended, Ended::Scheduled(_)),
        "the next request asked, and waits for its continuation: {outcome:?}"
    );
}

#[test]
fn a_turn_asked_to_go_now_makes_a_request_without_new_input() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.reply("r1", "Hello.", &[]);
    f.engine.send("chat", "input-1", "Hi", Value::Null).unwrap();
    assert_eq!(f.turn("chat").ended, Ended::Idle);
    assert_eq!(f.turn("chat").requests, 0, "an idle conversation waits");
    f.script.reply("r2", "Hello again.", &[]);
    let outcome = turn_now(&f, "chat");
    assert_eq!((outcome.requests, outcome.ended), (1, Ended::Idle));
    let requests = f.script.requests();
    assert_eq!(
        requests[1][..requests[0].len()],
        requests[0][..],
        "the same history, then the reply it already has"
    );
    assert_eq!(requests[1].len(), requests[0].len() + 1);

    // A continuation the engine scheduled for later goes now as well.
    for _ in 0..4 {
        f.script
            .then(vec![Step::Fail(ProviderError::transient("overloaded"))]);
    }
    f.engine
        .send("chat", "input-2", "Again", Value::Null)
        .unwrap();
    assert!(matches!(f.turn("chat").ended, Ended::Scheduled(_)));
    f.script.reply("r3", "Back.", &[]);
    let outcome = turn_now(&f, "chat");
    assert_eq!((outcome.requests, outcome.ended), (1, Ended::Idle));
    assert_eq!(f.script.unplayed(), 0);
}

#[test]
fn a_tool_that_stops_the_turn_leaves_its_call_open_for_the_next_turn() {
    let f = fixture(memory());
    f.chat("chat");
    f.script.reply(
        "r1",
        "Halting.",
        &[("c1", "halt", "{}"), ("c2", "count", "{}")],
    );
    f.engine.send("chat", "input-1", "Go", Value::Null).unwrap();
    match f.engine.turn("chat") {
        Err(Error::Host(message)) => assert_eq!(message, "the host is stopping"),
        other => panic!("{other:?}"),
    }
    let ids = f.ids("chat");
    assert!(ids.contains(&"call:c1".to_owned()));
    assert!(
        !ids.contains(&"result:c1".to_owned()),
        "nothing is recorded"
    );
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::InFlight);

    f.script.reply("r2", "Recovered.", &[]);
    let outcome = f.turn("chat");
    assert!(outcome.recovered);
    assert_eq!(
        f.result("chat", "result:c1")["failure"]["kind"],
        "interrupted"
    );
    assert!(
        f.texts("chat")
            .contains(&("result:c1".into(), String::new()))
    );
    assert_eq!(
        f.result("chat", "result:c2")["failure"]["kind"],
        "interrupted"
    );
    assert_eq!(f.runs.load(Ordering::SeqCst), 0, "nothing is repeated");
}

#[test]
fn a_failed_request_keeps_what_the_provider_answered() {
    let f = fixture(memory());
    f.chat("chat");
    let evidence = json!({"usage": {"input_tokens": 7, "output_tokens": 19}});
    f.script.then(vec![Step::Fail(
        ProviderError::transient("connection interrupted")
            .with_usage(
                TokenUsage {
                    input_tokens: Some(7),
                    output_tokens: Some(19),
                    ..TokenUsage::default()
                }
                .normalized(),
            )
            .with_evidence(evidence.clone()),
    )]);
    f.script.reply("r1", "Done.", &[]);
    f.engine.send("chat", "input-1", "Go", Value::Null).unwrap();
    assert_eq!(f.turn("chat").requests, 2);
    let ends: Vec<Value> = f
        .engine
        .entries(
            "chat",
            Window {
                kinds: &[kinds::MODEL_END],
                ..Window::default()
            },
        )
        .unwrap()
        .into_iter()
        .map(|entry| entry.body)
        .collect();
    assert_eq!(ends[0]["outcome"], "failed");
    assert_eq!(ends[0]["evidence"], evidence);
    assert_eq!(ends[0]["usage"]["total_tokens"], 26);
    assert!(ends[1].get("evidence").is_none());
    assert!(
        ends[1].get("usage").is_none(),
        "missing counts stay unknown"
    );
}

#[test]
fn a_long_turn_does_not_read_its_log_again_at_every_step() {
    let read = |calls: usize| {
        let log = Arc::new(support::InterruptedLog::default());
        let f = fixture_with(log.clone(), |settings| settings.max_iterations = calls + 1);
        f.chat("chat");
        for n in 0..calls {
            let (reply, call) = (format!("r{n}"), format!("c{n}"));
            f.script
                .reply(&reply, "Counting.", &[(&call, "count", "{}")]);
        }
        f.script.reply("last", "Done.", &[]);
        f.engine.send("chat", "ask", "Count", Value::Null).unwrap();
        log.rows.store(0, Ordering::SeqCst);
        assert_eq!(f.turn("chat").calls, calls);
        log.rows.load(Ordering::SeqCst)
    };
    let (short, long) = (read(10), read(40));
    assert!(
        long < short * 6,
        "4 times the calls read {long} entries, not {short}"
    );
}
