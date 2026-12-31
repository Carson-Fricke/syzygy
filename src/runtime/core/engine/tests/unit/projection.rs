use super::*;
use syzygy_runtime_contracts::{
    model::{Assignment, ProviderBinding},
    session::{MessageContent, correlation},
};

struct TestHost;
impl Host for TestHost {
    fn legacy_assignment(&self, namespace: Option<&str>, name: &str) -> bool {
        namespace == Some("tasks") && name == "assign"
    }
}

fn binding(account: &str) -> ProviderBinding {
    ProviderBinding {
        provider: "test".into(),
        model_id: "model".into(),
        account: account.into(),
    }
}

fn stored(direction: MessageDirection, content: MessageContent) -> StoredMessage {
    StoredMessage {
        source: content.source().to_owned(),
        message: SessionMessage::new("id", direction, content.into(), 5).unwrap(),
        data: Value::Null,
        actor: None,
        wake: false,
        answers: None,
    }
}

#[test]
fn replay_keeps_opaque_arguments_only_at_the_original_destination() {
    let source = binding("original");
    let other = binding("other");
    for assignment in [
        Some(Assignment::Encrypted),
        None,
        Some(Assignment::Plaintext),
    ] {
        let visible = assignment == Some(Assignment::Plaintext);
        // A recovered receipt may have normalized wrapped JSON. Equality of the
        // raw string and parsed arguments cannot be used to detect sensitive data.
        let raw = if visible {
            r#"{"message":"payload"}"#
        } else {
            r#"wrapped {"message":"payload"}"#
        };
        let request = ToolRequest::new("call", "assign", raw)
            .unwrap()
            .with_assignment(assignment);
        let fields = json!({
            "native":{"binding":source, "contract":null, "data":"private"},
            "calls":[{"namespace":"tasks"}],
            "reasoning":"private"
        });
        let receipt = stored(
            MessageDirection::Incoming,
            MessageContent::new(
                "done",
                crate::sources::TOOL,
                Some(correlation("id", "call", "assign").unwrap()),
                Some(
                    json!({"arguments":{"message":"payload"}})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                vec![],
            )
            .unwrap(),
        );
        for fork in [false, true] {
            let mut fields = fields.as_object().unwrap().clone();
            if fork {
                fields.remove("native");
            }
            let message = stored(
                MessageDirection::Outgoing,
                MessageContent::new(
                    "delegating",
                    crate::sources::MODEL,
                    None,
                    Some(fields),
                    vec![request.clone()],
                )
                .unwrap(),
            );
            let partial = incomplete(&message, IncompleteReason::MissingResults, &TestHost);
            let evidence = serde_json::to_string(&evidence(&message, &TestHost)).unwrap();
            for text in [evidence, format!("{partial:?}")] {
                assert_eq!(text.contains("payload"), visible);
                assert!(!text.contains("private"));
            }
            for destination in [&source, &other] {
                let origin = Origin(destination, None);
                let projected = group(&[&message, &receipt], 0, &[vec![1]], origin, &TestHost);
                let ModelItem::Assistant { reply, results } = projected else {
                    panic!()
                };
                let local = destination == &source && !fork;
                assert_eq!(!reply.replay.is_null(), local);
                assert_eq!(reply.calls[0].namespace.is_some(), local);
                assert_eq!(
                    format!("{:?}", reply.calls[0].input).contains("payload"),
                    visible || local
                );
                assert!(!format!("{results:?}").contains("payload"));
                assert!(
                    !format!("{:?}", ordinary(&receipt, origin, &TestHost)).contains("payload")
                );
            }
        }
    }
}

#[test]
fn plain_evidence_excludes_the_body_of_an_encrypted_delivery() {
    let mut message = stored(
        MessageDirection::Incoming,
        MessageContent::new("payload", crate::sources::PARENT, None, None, vec![]).unwrap(),
    );
    message.data = AgentRoute::task(
        "a",
        "b",
        "header".into(),
        Some((&binding("original"), None)),
    );
    assert_eq!(evidence(&message, &TestHost).content().text(), "");
    assert_eq!(message.message.content().text(), "payload");
}
