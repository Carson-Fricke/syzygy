use std::{sync::Arc, time::Duration};

use serde_json::{Value, json};
use syzygy_runtime_contracts::{
    MessageDirection,
    session::{MessageContent, SessionMessage},
};
use syzygy_runtime_storage::{Entry, NewEntry};

use super::*;
use crate::{
    agents::end_entry,
    entries::{self, Meta},
    kinds,
};

fn stored(position: u64, entry: NewEntry) -> Entry {
    Entry {
        workspace: "w".into(),
        conversation: "c".into(),
        position,
        id: entry.id,
        kind: entry.kind,
        answers: entry.answers,
        metadata: entry.metadata,
        body: entry.body,
    }
}

fn landed(position: u64, entry: NewEntry) -> Event {
    Event::read(stored(position, entry))
}

fn message(id: &str, source: &str, text: &str, result: Value) -> NewEntry {
    let result = result.as_object().cloned();
    let content = MessageContent::new(text, source, None, result, Vec::new()).unwrap();
    let message =
        SessionMessage::new(id, MessageDirection::Incoming, Arc::new(content), 0).unwrap();
    let meta = Meta {
        source,
        actor: None,
        wake: source != sources::RUNTIME,
        answers: None,
    };
    entries::message(&message, &Value::Null, meta).unwrap()
}

fn notice(id: &str, result: Value) -> NoticeKind {
    match landed(9, message(id, sources::RUNTIME, "A notice.", result)).fact {
        Fact::Notice(notice) => notice.kind,
        other => panic!("{other:?}"),
    }
}

fn status(id: NewEntry) -> Status {
    match landed(4, id).fact {
        Fact::Status(status) => status,
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_entry_the_engine_cannot_read_stays_whole() {
    let custom = landed(3, NewEntry::new("x", "host.custom", json!({"a": 1})));
    let Fact::Other(entry) = &custom.fact else {
        panic!("{custom:?}");
    };
    assert_eq!((entry.kind.as_str(), entry.position), ("host.custom", 3));
    let unreadable = landed(4, NewEntry::new("m", kinds::MESSAGE, json!({"message": 5})));
    assert!(matches!(unreadable.fact, Fact::Other(_)));
    let serialized = serde_json::to_value(&custom).unwrap();
    assert_eq!(
        serialized,
        json!({
            "conversation": "c",
            "position": 3,
            "id": "x",
            "type": "other",
            "detail": {"kind": "host.custom", "answers": null, "metadata": {}, "body": {"a": 1}},
        })
    );
}

#[test]
fn the_engine_reads_what_it_schedules_from_strictly_and_the_rest_as_it_can() {
    let call = stored(
        1,
        NewEntry::new("call:c1", kinds::CALL, json!({"call_id": 5})),
    );
    assert!(matches!(decode(&call), Err(Error::Invalid(_))));
    let effect = NewEntry::new("effect:c1:1", kinds::EFFECT, json!({"type": "teleport"}));
    assert!(
        decode(&stored(2, effect.clone())).unwrap().is_none(),
        "an effect a newer version wrote"
    );
    assert!(matches!(landed(2, effect).fact, Fact::Other(_)));
    let phase = stored(
        3,
        NewEntry::new("phase:p:1:entered", kinds::PHASE, json!({})),
    );
    assert!(decode(&phase).unwrap().is_none());
}

#[test]
fn stored_bodies_read_back_as_written() {
    let start = RequestStart {
        contract: None,
        binding: serde_json::from_value(
            serde_json::json!({"provider":"test","account":"test","model_id":"test"}),
        )
        .unwrap(),
        invocation: "7".into(),
        through: 6,
        snapshot: "sha256:0".into(),
        profile: "main".into(),
        purpose: None,
        detail: None,
        audit: Some(json!({"model": "m"})),
    };
    let entry = entries::model_start(&start);
    assert_eq!(
        entry.body["request"],
        json!({"model": "m"}),
        "the log's own key"
    );
    assert_eq!(
        landed(7, entry).fact,
        Fact::RequestStarted(start),
        "a request start"
    );
    let mut end = RequestEnd::interrupted("7", Interrupt::Steered);
    end.failure = Some(Failure::from(
        json!({"kind": "x", "message": "m", "extra": 1}),
    ));
    let entry = entries::model_end(&end);
    assert_eq!(
        (
            &entry.body["outcome"],
            &entry.body["reason"],
            &entry.body["failure"]["extra"]
        ),
        (&json!("interrupted"), &json!("steered"), &json!(1))
    );
    assert!(
        entry.body.get("usage").is_none(),
        "absent fields stay absent"
    );
    assert_eq!(landed(8, entry).fact, Fact::RequestEnded(end));
    let awaiting = Awaiting::new("job-1", "job");
    let entry = entries::pending(&awaiting);
    assert_eq!(
        (&entry.body["call_id"], &entry.body["tool"]),
        (&json!(""), &json!("")),
        "no call is an empty name in the log"
    );
    assert_eq!(landed(9, entry).fact, Fact::Awaiting(awaiting));
}

#[test]
fn statuses_say_their_state_and_terminal_ones_their_term() {
    let ended = status(end_entry(1, Lifecycle::Completed, &json!({"answer": 42})));
    assert_eq!(
        ended,
        Status::Ended {
            term: 1,
            outcome: Lifecycle::Completed,
            result: json!({"answer": 42}),
        }
    );
    assert!(matches!(
        status(end_entry(3, Lifecycle::Failed, &Value::Null)),
        Status::Ended {
            term: 3,
            outcome: Lifecycle::Failed,
            ..
        }
    ));
    let failure =
        json!({"kind": failures::REJECTED, "message": "busy", "status": 503, "recoverable": true});
    let retry = status(entries::status(
        1,
        json!({"state": "retry", "at": 61_000, "attempt": 2, "position": 7, "failure": failure}),
    ));
    let Status::Retry {
        at,
        attempt,
        position,
        failure,
    } = retry
    else {
        panic!("{retry:?}");
    };
    assert_eq!(at, time(61_000));
    assert_eq!((attempt, position), (2, 7));
    let failure = failure.unwrap();
    assert_eq!((failure.status, failure.recoverable), (Some(503), true));
    assert_eq!(
        status(entries::status(
            2,
            json!({"state": "blocked", "reason": "no route"})
        )),
        Status::Blocked {
            position: None,
            failure: None,
            reason: Some("no route".into()),
            notice: None,
        }
    );
    assert!(matches!(
        status(entries::status(3, json!({"state": "mystery"}))),
        Status::Other { name, .. } if name == "mystery"
    ));
    assert!(matches!(
        status(entries::status(4, json!({"state": "retry"}))),
        Status::Other { .. }
    ));
    assert_eq!(
        status(entries::status(6, json!({"state": "running"}))),
        Status::Running,
        "a blocked run went on"
    );
    assert!(
        matches!(
            status(entries::status(5, json!({"state": "cancelled"}))),
            Status::Ended {
                term: 1,
                outcome: Lifecycle::Cancelled,
                ..
            }
        ),
        "a terminal state ends the conversation whatever its id"
    );
}

#[test]
fn notices_say_what_they_tell() {
    assert_eq!(
        notice(
            "notice:usage:5",
            json!({"context_usage": {
                "window_tokens": 1000,
                "estimated_input_tokens": 400,
                "estimated_used_percent": 40,
                "reserved_output_tokens": 100,
                "reserved_safety_tokens": 50,
                "remaining_input_tokens": 450,
            }})
        ),
        NoticeKind::Usage {
            usage: ContextUsage {
                window_tokens: 1000,
                estimated_input_tokens: 400,
                estimated_used_percent: 40.0,
                reserved_output_tokens: 100,
                reserved_safety_tokens: 50,
                remaining_input_tokens: 450,
            }
        }
    );
    assert_eq!(
        notice(
            "notice:evidence:7",
            json!({"evidence_selection_failure": "unavailable"})
        ),
        NoticeKind::Unselected {
            reason: "unavailable".into()
        }
    );
    assert_eq!(
        notice(
            "notice:yield:8",
            json!({"continuation": {"attempt": 1, "resume_at": 12.5}})
        ),
        NoticeKind::Yielded { at: time(12_500) }
    );
    let recovery = notice(
        "notice:recovery:3",
        json!({"providerRecovery": {"invocationId": "3", "attempt": 2, "delaySeconds": 1.5, "failure": {"kind": "provider_truncated"}}}),
    );
    let NoticeKind::Recovery {
        invocation,
        attempt,
        delay,
        failure,
    } = recovery
    else {
        panic!("{recovery:?}");
    };
    assert_eq!((invocation.as_str(), attempt), ("3", 2));
    assert_eq!(delay, Duration::from_millis(1_500));
    assert_eq!(failure.unwrap().kind, failures::TRUNCATED);
    assert_eq!(
        notice(
            "notice:status:2",
            json!({"failure": {"kind": "provider_rejected"}, "blocked": {"input_position": 6}})
        ),
        NoticeKind::Blocked {
            failure: Failure::read(&json!({"kind": "provider_rejected"})),
            input: Some(6),
        }
    );
    assert_eq!(
        notice("notice:interrupted:9", Value::Null),
        NoticeKind::Interrupted
    );
    assert_eq!(notice("notice:other", json!({})), NoticeKind::Other);

    let report = landed(
        5,
        message(
            "report:recovery:kid:status:1",
            sources::CHILD,
            "Child kid is continuing.",
            json!({"childRecovery": {"sub_agent_id": "kid", "failure": {"kind": "provider_unreachable"}}}),
        ),
    );
    let Fact::Notice(report) = report.fact else {
        panic!("{report:?}");
    };
    assert!(matches!(
        report.kind,
        NoticeKind::ChildRecovering { ref child, .. } if child == "kid"
    ));
}

#[test]
fn messages_are_read_by_direction_link_answer_and_source() {
    let input = landed(2, message("hi", sources::OPERATOR, "Hello", Value::Null));
    assert!(matches!(&input.fact, Fact::Input(stored) if stored.steers()));
    let agent = landed(
        3,
        message("note", sources::AGENT, "From a peer", Value::Null),
    );
    assert!(matches!(agent.fact, Fact::Input(_)));

    let content = MessageContent::new(
        "Sub-agent helper (kid#2) ended: completed.",
        sources::CHILD,
        None,
        json!({"subAgentId": "kid", "status": "completed"})
            .as_object()
            .cloned(),
        Vec::new(),
    )
    .unwrap();
    let message = SessionMessage::new(
        ids::returned("kid#2"),
        MessageDirection::Incoming,
        Arc::new(content),
        0,
    )
    .unwrap();
    let meta = Meta {
        source: sources::CHILD,
        actor: None,
        wake: true,
        answers: Some(ids::pending("kid#2")),
    };
    let returned = landed(4, entries::message(&message, &Value::Null, meta).unwrap());
    let Fact::Returned(returned) = returned.fact else {
        panic!("{returned:?}");
    };
    assert_eq!(
        (
            returned.handle.as_str(),
            returned.child.as_str(),
            returned.term
        ),
        ("kid#2", "kid", 2)
    );
    assert_eq!(returned.status, Some(Lifecycle::Completed));
}

#[test]
fn controls_phases_and_outcomes_are_typed() {
    let steer = landed(
        5,
        entries::control(
            "steer:3",
            "steer",
            json!({"action": "steer", "epoch": 3, "detail": {"message": "Faster"}}),
        ),
    );
    let Fact::Control(control) = &steer.fact else {
        panic!("{steer:?}");
    };
    assert_eq!(
        (control.request.as_str(), &control.action, control.epoch),
        ("steer:3", &ControlAction::Steer, Some(3))
    );
    assert_eq!(control.detail["message"], "Faster");
    let serialized = serde_json::to_value(&steer).unwrap();
    assert_eq!(serialized["type"], "control");
    assert_eq!(serialized["detail"]["action"], "steer");

    let entered = landed(
        6,
        NewEntry::new(
            "phase:draft:1:entered",
            kinds::PHASE,
            json!({
                "event": "entered", "phase": "draft", "attempt": 1, "attempt_id": "a1",
                "inputs": [], "source": null, "kind": "agent", "handle": "kid",
                "agent": "kid", "participants": ["helper"],
            }),
        ),
    );
    let Fact::Phase(phase) = entered.fact else {
        panic!("{entered:?}");
    };
    assert_eq!(
        (
            phase.phase.as_str(),
            phase.attempt,
            phase.attempt_id.as_deref()
        ),
        ("draft", 1, Some("a1"))
    );
    assert!(matches!(
        phase.step,
        PhaseStep::Entered { ref kind, ref participants, .. }
            if kind == "agent" && participants == &["helper"]
    ));

    let finished = landed(
        7,
        NewEntry::new(
            kinds::FINISHED,
            kinds::FINISHED,
            json!({"outcome": "completed", "route": "done"}),
        ),
    );
    assert!(matches!(
        finished.fact,
        Fact::Finished(Finished { outcome: Lifecycle::Completed, ref detail })
            if detail.get("route") == Some(&json!("done"))
    ));
}

#[test]
fn failures_keep_their_whole_record() {
    assert_eq!(Failure::read(&Value::Null), None);
    assert_eq!(Failure::read(&json!({"message": "no kind"})), None);
    let record = json!({
        "kind": "tool", "message": "it broke", "tool": "echo",
        "certainty": "unknown_outcome", "retry_safe": false,
    });
    let failure = Failure::read(&record).unwrap();
    assert_eq!(failure.certainty, Some(Certainty::UnknownOutcome));
    assert_eq!(failure.detail, record);
    assert_eq!(
        serde_json::to_value(&failure).unwrap()["certainty"],
        "unknown_outcome"
    );
}

#[test]
fn the_fold_applies_each_position_once_and_keeps_lifecycle_facts_apart() {
    let created = landed(
        1,
        NewEntry::conversation(None, [("kind".to_owned(), "chat".to_owned())].into()),
    );
    let input = landed(2, message("hi", sources::OPERATOR, "Hello", Value::Null));
    let mut transcript = Transcript::new([created.clone()]);
    assert_eq!(transcript.apply(input.clone()), Some(0));
    assert_eq!(transcript.apply(input), None, "a position applies once");
    assert_eq!(transcript.apply(created), None);
    assert!(matches!(
        transcript.other[..],
        [Event {
            fact: Fact::Created(_),
            ..
        }]
    ));
    assert_eq!(transcript.current(), Some(0));

    let ended = landed(3, end_entry(1, Lifecycle::Failed, &Value::Null));
    assert_eq!(transcript.apply(ended), Some(0));
    assert_eq!(
        transcript.turns[0].end,
        Some(TurnEnd {
            cause: Cause::Failed,
            position: 3,
        })
    );
}

#[test]
fn only_trusted_legacy_assignments_recover_the_delivery_binding() {
    let destination = crate::configuration::ProviderBinding {
        account: "original".into(),
        provider: "test".into(),
        model_id: "model".into(),
    };
    for source in [sources::PARENT, sources::OPERATOR] {
        let entry = stored(1, message("initial", source, "payload", Value::Null));
        let mut input = crate::StoredMessage::read(&entry).unwrap();
        input.data = json!({"agent_route":{"author":"a","recipient":"b","payload_start":0}});
        input.bind_legacy_assignment(&destination);
        let mut changed = destination.clone();
        changed.account = "different".into();
        input.bind_legacy_assignment(&changed);
        if source == sources::PARENT {
            assert_eq!(input.data["agent_route"]["binding"], json!(destination));
        } else {
            assert!(input.data["agent_route"].get("binding").is_none());
            assert!(input.encrypted_assignment().is_none());
        }
    }
}
