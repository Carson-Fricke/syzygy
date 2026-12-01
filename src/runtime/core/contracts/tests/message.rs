//! Messages keep one stable JSON shape across stores and round-trip exactly.

use serde_json::{Value, json};
use syzygy_runtime_contracts::{
    ToolCorrelation,
    message::{Body, Incoming, Message, Outgoing, Source},
    model::{ModelReply, ToolCall, ToolInput},
};

fn round_trip(message: &Message, expected: Value) {
    let encoded = serde_json::to_value(message).unwrap();
    assert_eq!(encoded, expected);
    assert_eq!(
        &serde_json::from_value::<Message>(encoded).unwrap(),
        message
    );
}

#[test]
fn messages_encode_direction_source_and_state_explicitly() {
    round_trip(
        &Message {
            id: "turn-1".into(),
            body: Body::Incoming(Incoming {
                source: Source::Operator,
                text: "Read the notes.".into(),
                answers: None,
            }),
        },
        json!({"id":"turn-1","body":{"direction":"incoming","source":"operator","text":"Read the notes."}}),
    );
    let call = ToolCall {
        call_id: "call-1".into(),
        namespace: Some("workspace".into()),
        name: "read".into(),
        input: ToolInput::Function {
            arguments: r#"{"path":"notes.md"}"#.into(),
        },
    };
    round_trip(
        &Message {
            id: "resp-1".into(),
            body: Body::Outgoing(Outgoing::Complete(ModelReply {
                id: "resp-1".into(),
                text: String::new(),
                calls: vec![call],
                replay: json!({"provider":"fixture"}),
            })),
        },
        json!({"id":"resp-1","body":{"direction":"outgoing","state":"complete","id":"resp-1",
            "text":"","calls":[{"call_id":"call-1","namespace":"workspace","name":"read",
            "input":{"kind":"function","arguments":"{\"path\":\"notes.md\"}"}}],
            "replay":{"provider":"fixture"}}}),
    );
    round_trip(
        &Message {
            id: "result:call-1".into(),
            body: Body::Incoming(Incoming {
                source: Source::Tool,
                text: "notes".into(),
                answers: Some(ToolCorrelation {
                    request_message_id: "resp-1".into(),
                    request_id: "call-1".into(),
                    tool_name: "read".into(),
                }),
            }),
        },
        json!({"id":"result:call-1","body":{"direction":"incoming","source":"tool","text":"notes",
            "answers":{"request_message_id":"resp-1","request_id":"call-1","tool_name":"read"}}}),
    );
    round_trip(
        &Message {
            id: "stopped:turn-1".into(),
            body: Body::Outgoing(Outgoing::Interrupted {
                text: "Half an ans".into(),
            }),
        },
        json!({"id":"stopped:turn-1","body":{"direction":"outgoing","state":"interrupted","text":"Half an ans"}}),
    );
}
