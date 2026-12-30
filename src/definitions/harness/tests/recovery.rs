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
