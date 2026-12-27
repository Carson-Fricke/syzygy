//! Offline CPU probes. Run with --ignored --nocapture --test-threads=1.
use crate::{
    desktop::{Transcript, sidebar},
    support,
};
use runtime::{
    contracts::{
        MessageDirection,
        session::{MessageContent, SessionMessage},
    },
    engine::{
        StoredMessage,
        read::{Event, Fact},
        sources,
    },
};
use std::{hint::black_box, sync::Arc, time::Instant};

fn probe<T>(label: &str, run: impl Fn() -> T) {
    drop(black_box(run()));
    let mut samples = [std::time::Duration::ZERO; 5];
    for sample in &mut samples {
        let start = Instant::now();
        let result = black_box(run());
        *sample = start.elapsed();
        drop(result);
    }
    samples.sort();
    println!("{label} median {:?} samples {samples:?}", samples[2]);
}

#[test]
#[ignore = "desktop performance probe"]
fn perf_probe_transcript() {
    let content = Arc::new(
        MessageContent::new(
            "Explain the workspace",
            sources::OPERATOR,
            None,
            None,
            vec![],
        )
        .unwrap(),
    );
    let mut events = Vec::new();
    for i in 0..4000 {
        let id = format!("input-{i}");
        let position = 2 * i + 1;
        let input = StoredMessage {
            message: SessionMessage::new(
                id.clone(),
                MessageDirection::Incoming,
                content.clone(),
                position,
            )
            .unwrap(),
            data: serde_json::Value::Null,
            source: sources::OPERATOR.into(),
            actor: None,
            wake: true,
            answers: None,
        };
        events.push(Event {
            conversation: "chat".into(),
            id,
            position,
            fact: Fact::Input(input),
        });
        events.push(Event {
            conversation: "chat".into(),
            id: format!("ack-{i}"),
            position: position + 1,
            fact: Fact::Acknowledged(position),
        });
    }
    probe("desktop transcript 4000 input/ack pairs", || {
        let mut transcript = Transcript::default();
        for event in &events {
            transcript.apply(event);
        }
        assert_eq!(transcript.turns.len(), 4000);
        assert!(transcript.turns.last().unwrap().summary.is_some());
        transcript
    });
}

#[test]
#[ignore = "desktop performance probe"]
fn perf_probe_markdown() {
    probe("streamed Markdown 80 appended paragraphs", || {
        let mut document = super::Markdown::default();
        let mut text = String::new();
        for i in 1..=80 {
            text.push_str(
                "A paragraph with **emphasis** and a link to [docs](https://example.invalid).\n\n",
            );
            let blocks = document.update(&text);
            assert_eq!(black_box(blocks.len()), i);
        }
    });
}

#[test]
#[ignore = "desktop performance probe"]
fn perf_probe_sidebar() {
    let workspace = tempfile::tempdir().unwrap();
    let store = support::chats();
    let binding = support::binding(workspace.path());
    for i in 0..100 {
        store.create(&format!("chat-{i}"), &binding).unwrap();
    }
    probe("sidebar 100 saved chats", || {
        let rows = sidebar::load(&store, workspace.path()).unwrap();
        assert_eq!(rows.1.len(), 100);
        rows
    });
}
