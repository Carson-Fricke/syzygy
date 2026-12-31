use runtime::{
    contracts::{
        MessageDirection,
        model::Assignment,
        session::{MessageContent, SessionMessage},
    },
    engine::{StoredMessage, read::CallRequest, sources},
};
use std::sync::Arc;
use syzygy_harness::presentation::{ENCRYPTED, ENCRYPTED_MESSAGE, agent_message, arguments};

#[test]
fn only_a_recorded_agent_sender_unwraps_a_message() {
    let input = |source: &str, actor: Option<&str>, text: &str| StoredMessage {
        message: SessionMessage::new(
            "message",
            MessageDirection::Incoming,
            Arc::new(MessageContent::new(text, source, None, None, Vec::new()).unwrap()),
            0,
        )
        .unwrap(),
        data: serde_json::Value::Null,
        source: source.into(),
        actor: actor.map(Into::into),
        wake: true,
        answers: None,
    };
    let wrapped = "<teammate-message teammate_id=\"agent-1\">\nFound &lt;three&gt; &amp;lt; more\n</teammate-message>";
    let read = |message: &StoredMessage| {
        agent_message(message).map(|(sender, text)| (sender.to_owned(), text.into_owned()))
    };
    let from = |sender: &str, text: &str| Some((sender.to_owned(), text.to_owned()));

    let message = input(sources::AGENT, Some("agent-1"), wrapped);
    assert_eq!(read(&message), from("agent-1", "Found <three> &lt; more"));
    // A follow-up from the parent has no envelope.
    let message = input(sources::PARENT, Some("chat"), "Check fork too");
    assert_eq!(read(&message), from("chat", "Check fork too"));
    // The envelope can't name a different sender than the delivery does.
    let message = input(sources::AGENT, Some("agent-2"), wrapped);
    assert_eq!(read(&message), from("agent-2", wrapped));
    // An operator can type or paste the same text.
    assert_eq!(read(&input(sources::OPERATOR, None, wrapped)), None);
    assert_eq!(
        read(&input(sources::OPERATOR, Some("agent-1"), wrapped)),
        None
    );
    // An assignment without a recorded sender stays an assignment.
    assert_eq!(read(&input(sources::PARENT, None, "Count the files")), None);

    let mut message = input(sources::AGENT, Some("agent-1"), "ciphertext");
    message.data = serde_json::json!({"agent_route": {"assignment": "encrypted"}});
    assert!(message.encrypted_assignment().is_some());
    assert_eq!(read(&message), from("agent-1", ENCRYPTED_MESSAGE));
}

#[test]
fn opaque_assignment_previews_fail_closed_on_malformed_input() {
    let mut call = CallRequest {
        id: "call".into(),
        name: "send_message".into(),
        namespace: Some("collaboration".into()),
        arguments: String::new(),
        assignment: None,
        custom: false,
    };
    for raw in [
        "secret",
        r#""secret""#,
        r#"["secret"]"#,
        r#"{"unknown":"secret"}"#,
    ] {
        call.arguments = raw.into();
        for assignment in [None, Some(Assignment::Encrypted)] {
            call.assignment = assignment;
            assert_eq!(arguments(&call), ENCRYPTED);
        }
        call.assignment = Some(Assignment::Plaintext);
        assert_eq!(arguments(&call), raw);
    }
}
