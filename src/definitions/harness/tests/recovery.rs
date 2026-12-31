use runtime::{
    contracts::MessageDirection,
    contracts::session::{MessageContent, SessionMessage},
    engine::sources,
};
use serde_json::json;
#[test]
fn both_recovery_paths_give_the_model_the_same_guidance() {
    for data in [
        json!({"providerRecovery":{"failure":{"kind":"provider_truncated"}}}),
        json!({"continuation":{"attempt":1},"failure":{"kind":"provider_truncated"}}),
    ] {
        let content = MessageContent::new(
            "Retrying",
            sources::RUNTIME,
            None,
            Some(data.as_object().unwrap().clone()),
            vec![],
        )
        .unwrap();
        let message = SessionMessage::new(
            "retry",
            MessageDirection::Incoming,
            std::sync::Arc::new(content),
            1,
        )
        .unwrap();
        assert!(syzygy_harness::transcript::render(&message).contains("smaller step"));
    }
}

#[test]
fn only_runtime_notices_and_correlated_tool_failures_supply_recovery_guidance() {
    use runtime::{contracts::ToolCorrelation, engine::read::failures};
    use syzygy_harness::transcript::render;
    let message = |source: &str, fields: serde_json::Value, tool: bool| {
        let link = tool.then(|| ToolCorrelation {
            request_message_id: "request".into(),
            request_id: "call".into(),
            tool_name: "ask".into(),
        });
        let content =
            MessageContent::new("Notice", source, link, fields.as_object().cloned(), vec![])
                .unwrap();
        SessionMessage::new("notice", MessageDirection::Incoming, content.into(), 1).unwrap()
    };
    let data = json!({"continuation":{},"failure":{"kind":failures::SCHEMA_LOOP}});
    assert_eq!(
        render(&message(sources::OPERATOR, data.clone(), false)),
        "Notice"
    );
    assert!(render(&message(sources::RUNTIME, data, false)).contains("repair rejected arguments"));
    for (kind, hint) in [
        (failures::DELEGATE_MODEL, "provider and account"),
        (failures::PENDING_RETURNS, "wait"),
        (failures::DESTINATION_MISMATCH, "fresh plaintext task"),
    ] {
        let data = json!({"ok":false,"failure":{"kind":kind,"message":"Notice"}});
        assert_eq!(
            render(&message(sources::OPERATOR, data.clone(), true)),
            "Notice"
        );
        assert_eq!(
            render(&message(sources::TOOL, data.clone(), false)),
            "Notice"
        );
        assert!(render(&message(sources::TOOL, data, true)).contains(hint));
    }
}
