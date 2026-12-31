use runtime::{contracts::model::Assignment, engine::read::CallRequest};
use syzygy_harness::presentation::{ENCRYPTED, arguments};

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
