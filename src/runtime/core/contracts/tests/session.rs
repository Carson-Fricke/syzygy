//! FCA's session messages: the JSON FCA stores round-trips byte for byte, and
//! the rules reject what FCA rejects, in FCA's words. The fixture was captured
//! from FCA's own message classes by `capture_fca_session_messages.py` and is
//! frozen.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use syzygy_runtime_contracts::{
    MessageDirection, ToolCorrelation,
    session::{self, MessageContent, MessageError, SessionMessage, ToolRequest},
};

#[derive(Deserialize)]
struct Fixture {
    stored: Vec<String>,
    rejected: Vec<Rejected>,
    malformed: Vec<Value>,
}

#[derive(Deserialize)]
struct Rejected {
    kind: String,
    arguments: Vec<Value>,
    error: String,
}

#[test]
fn blank_replies_and_identity_validation_use_the_same_whitespace() {
    for (text, blank) in [
        ("", true),
        (" \t\r\n\u{1c}\u{1d}\u{1e}\u{1f}\u{2003}", true),
        ("\u{1c}word\u{1f}", false),
        ("\u{200b}", false),
    ] {
        assert_eq!(session::blank(text), blank);
        assert_eq!(session::nonblank(text.into(), "field").is_err(), blank);
    }
}

fn fixture() -> Fixture {
    serde_json::from_str(include_str!("fca_session_messages.json")).unwrap()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn request(arguments: &[Value]) -> Result<ToolRequest, MessageError> {
    ToolRequest::new(
        text(&arguments[0]),
        text(&arguments[1]),
        text(&arguments[2]),
    )
}

fn correlation(arguments: &[Value]) -> Result<ToolCorrelation, MessageError> {
    session::correlation(
        text(&arguments[0]),
        text(&arguments[1]),
        text(&arguments[2]),
    )
}

/// Content from the capture's `[text, source, correlation, result, requests]`.
fn content(arguments: &[Value]) -> Result<MessageContent, MessageError> {
    let part = |index: usize| arguments.get(index).filter(|value| !value.is_null());
    let link = part(2)
        .map(|link| correlation(link.as_array().unwrap()))
        .transpose()?;
    let result = part(3).map(|result| result.as_object().unwrap().clone());
    let requests = part(4)
        .map(|requests| {
            requests
                .as_array()
                .unwrap()
                .iter()
                .map(|request| self::request(request.as_array().unwrap()))
                .collect()
        })
        .transpose()?
        .unwrap_or_default();
    MessageContent::new(
        text(&arguments[0]),
        text(&arguments[1]),
        link,
        result,
        requests,
    )
}

fn message(arguments: &[Value]) -> Result<SessionMessage, MessageError> {
    let content = content(arguments[2].as_array().unwrap())?;
    let direction = MessageDirection::from_name(text(&arguments[1]))?;
    SessionMessage::new(text(&arguments[0]), direction, Arc::new(content), 0)
}

/// The same parts as the JSON FCA would store.
fn stored_form(kind: &str, arguments: &[Value]) -> Value {
    match kind {
        "request" => json!({"id": arguments[0], "name": arguments[1], "arguments": arguments[2]}),
        "correlation" => json!({
            "request_message_id": arguments[0],
            "request_id": arguments[1],
            "tool_name": arguments[2],
        }),
        "content" => {
            let part = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Null);
            let link = match part(2) {
                Value::Null => Value::Null,
                link => stored_form("correlation", link.as_array().unwrap()),
            };
            let requests: Vec<Value> = match part(4) {
                Value::Null => Vec::new(),
                requests => requests
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|request| stored_form("request", request.as_array().unwrap()))
                    .collect(),
            };
            json!({
                "text": arguments[0],
                "source": arguments[1],
                "correlation": link,
                "result": part(3),
                "requests": requests,
            })
        }
        _ => json!({
            "message_id": arguments[0],
            "direction": arguments[1],
            "content": stored_form("content", arguments[2].as_array().unwrap()),
            "position": 0,
        }),
    }
}

/// Why the stored form of these parts does not decode.
fn decode_error(kind: &str, arguments: &[Value]) -> String {
    let value = stored_form(kind, arguments);
    let error = match kind {
        "request" => serde_json::from_value::<ToolRequest>(value).err(),
        "correlation" => serde_json::from_value::<MessageContent>(json!({
            "text": "", "source": "tool", "correlation": value,
        }))
        .err(),
        "content" => serde_json::from_value::<MessageContent>(value).err(),
        _ => serde_json::from_value::<SessionMessage>(value).err(),
    };
    error.expect("the stored form decodes").to_string()
}

#[test]
fn stored_messages_round_trip_exactly() {
    for stored in fixture().stored {
        let message: SessionMessage = serde_json::from_str(&stored).unwrap();
        assert_eq!(serde_json::to_string(&message).unwrap(), stored);
    }
}

#[test]
fn parts_and_stored_json_are_rejected_in_fcas_words() {
    for case in fixture().rejected {
        let arguments = &case.arguments;
        let error = match case.kind.as_str() {
            "request" => request(arguments).err(),
            "correlation" => correlation(arguments).err(),
            "content" => content(arguments).err(),
            _ => message(arguments).err(),
        };
        let error = error.unwrap_or_else(|| panic!("accepted {} {arguments:?}", case.kind));
        assert_eq!(error.to_string(), case.error, "{} {arguments:?}", case.kind);
        assert_eq!(decode_error(&case.kind, arguments), case.error);
    }
}

#[test]
fn stored_json_with_unknown_or_mistyped_fields_is_rejected() {
    for value in fixture().malformed {
        assert!(
            serde_json::from_value::<SessionMessage>(value.clone()).is_err(),
            "accepted {value}"
        );
    }
}

#[test]
fn optional_parts_take_fcas_defaults() {
    let message: SessionMessage = serde_json::from_value(json!({
        "message_id": "reply",
        "direction": "outgoing",
        "content": {"text": "", "source": "agent", "requests": [{"id": "c", "name": "list"}]},
    }))
    .unwrap();
    assert_eq!(message.position(), 0);
    let content = message.content();
    assert_eq!(content.correlation(), None);
    assert_eq!(content.result(), None);
    assert_eq!(content.requests()[0].arguments(), "");
}

#[test]
fn a_message_moved_to_another_position_shares_its_content() {
    let mut result = Map::new();
    result.insert("ok".into(), Value::Bool(true));
    let content = MessageContent::new(
        "notes",
        "tool",
        Some(session::correlation("reply", "c", "read").unwrap()),
        Some(result),
        Vec::new(),
    )
    .unwrap();
    let message =
        SessionMessage::new("result:c", MessageDirection::Incoming, Arc::new(content), 1).unwrap();
    let moved = message.at(7);
    assert_eq!(moved.position(), 7);
    assert_eq!(moved.message_id(), "result:c");
    assert!(Arc::ptr_eq(moved.content(), message.content()));
}
