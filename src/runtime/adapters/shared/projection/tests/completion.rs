//! A streamed completion assembles tool calls by index without exposing their
//! partial arguments, and a malformed or truncated stream never completes.

use serde_json::{Value, json};
use syzygy_provider_projection::{CompletionStream, StreamCompletion, completion_failure};
use syzygy_runtime_contracts::model::ErrorKind;
use syzygy_runtime_contracts::{OutputChannel, OutputDelta};

#[test]
fn empty_hosted_replies_keep_their_kind_for_summary_recovery() {
    for finish in [None, Some("stop"), Some("end_turn")] {
        assert_eq!(
            completion_failure(finish, true).unwrap().kind,
            ErrorKind::Empty
        );
        assert!(completion_failure(finish, false).is_none());
    }
    assert_eq!(
        completion_failure(Some("length"), true).unwrap().kind,
        ErrorKind::Truncated
    );
}

/// Feed every event; the completion if the stream produced one.
fn complete(events: &[&str]) -> (Option<StreamCompletion>, Vec<OutputDelta>) {
    let mut stream = CompletionStream::default();
    let mut deltas = Vec::new();
    for event in events {
        match stream.push(event, |delta| deltas.push(delta)) {
            Ok(Some(completion)) => return (Some(completion), deltas),
            Ok(None) => {}
            Err(_) => return (None, deltas),
        }
    }
    (None, deltas)
}

#[test]
fn tool_calls_assemble_by_index_without_partial_arguments() {
    let events = [
        json!({"choices": [{"delta": {"reasoning": "Plan", "tool_calls": [
            {"index": 1, "id": "two", "function": {"name": "second", "arguments": "{"}},
            {"index": 0, "id": "one", "function": {"name": "first", "arguments": "{\"x\":"}}
        ]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [
            {"index": 0, "id": null, "function": {"name": null, "arguments": "1}"}},
            {"index": 1, "id": "two", "function": {"arguments": "}"}}
        ]}, "finish_reason": "tool_calls"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 7, "completion_tokens": 9},
            "id": "generation", "provider": "upstream"}),
    ]
    .map(|event| event.to_string());
    let mut frames: Vec<&str> = events.iter().map(String::as_str).collect();
    frames.push("[DONE]");
    let (completion, deltas) = complete(&frames);
    assert_eq!(
        deltas,
        [OutputDelta {
            channel: OutputChannel::Reasoning,
            text: "Plan".into()
        }]
    );
    let body = completion.expect("a completed stream").body;
    let calls: Vec<Value> = body["choices"][0]["message"]["tool_calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|call| {
            json!([
                call["id"],
                call["function"]["name"],
                call["function"]["arguments"]
            ])
        })
        .collect();
    assert_eq!(
        calls,
        [
            json!(["one", "first", "{\"x\":1}"]),
            json!(["two", "second", "{}"])
        ]
    );
    assert_eq!(
        body["usage"],
        json!({"prompt_tokens": 7, "completion_tokens": 9})
    );
    assert_eq!(
        (&body["id"], &body["provider"]),
        (&json!("generation"), &json!("upstream"))
    );
}

#[test]
fn malformed_or_truncated_streams_never_complete() {
    let cases: [&[&str]; 10] = [
        &[],
        &["[DONE]"],
        &["broken JSON"],
        &["[]"],
        &[r#"{"choices":[{"delta":{"content":"partial"}}]}"#],
        &[r#"{"error":{"message":"failed"}}"#],
        &[r#"{"choices":[{"finish_reason":"error"}]}"#, "[DONE]"],
        &[r#"{"choices":[{"delta":{"tool_calls":[{"index":-1}]}}]}"#],
        &[r#"{"choices":[{"delta":{"content":false}}]}"#],
        &[
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            r#"{"choices":[{"delta":{"content":"late"}}]}"#,
            "[DONE]",
        ],
    ];
    for events in cases {
        assert!(complete(events).0.is_none(), "{events:?} completed");
    }
}
