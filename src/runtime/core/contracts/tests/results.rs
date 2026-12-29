//! Tool results and effects in the one shape every provider and reader uses.

use serde_json::{Value, json};
use syzygy_runtime_contracts::model::{
    ChangeKind, CommandRun, FileChange, Part, PlanStep, PlanUpdate, StepStatus, ToolEffect,
    ToolOutput,
};

#[test]
fn a_result_keeps_its_parts_in_order_and_says_when_it_failed() {
    let output = ToolOutput {
        preserve_parts: false,
        parts: vec![
            Part::Text {
                text: "Read logo.png".into(),
            },
            Part::Image {
                media_type: "image/png".into(),
                data: "iVBORw0KGgo=".into(),
            },
            Part::Json {
                value: json!({"width": 640, "height": 480}),
            },
        ],
        error: false,
    };
    let stored = serde_json::to_value(&output).unwrap();
    assert_eq!(
        stored,
        json!({"parts": [
            {"type": "text", "text": "Read logo.png"},
            {"type": "image", "media_type": "image/png", "data": "iVBORw0KGgo="},
            {"type": "json", "value": {"width": 640, "height": 480}},
        ]})
    );
    assert_eq!(
        serde_json::from_value::<ToolOutput>(stored).unwrap(),
        output
    );
    let failed = ToolOutput::text("no such file").failed();
    assert_eq!(
        serde_json::to_value(&failed).unwrap(),
        json!({"parts": [{"type": "text", "text": "no such file"}], "error": true})
    );
}

#[test]
fn text_alone_shows_data_as_json_and_names_each_image() {
    let output = ToolOutput {
        preserve_parts: false,
        parts: vec![
            Part::Text {
                text: "Two parts follow.".into(),
            },
            Part::Json {
                value: json!({"b": 1, "a": [true, null]}),
            },
            Part::Image {
                media_type: "image/jpeg".into(),
                data: "/9j/".into(),
            },
        ],
        error: true,
    };
    assert_eq!(
        output.to_text(),
        "Two parts follow.\n{\"b\":1,\"a\":[true,null]}\n[image/jpeg image not shown]"
    );
    assert_eq!(ToolOutput::text("plain").to_text(), "plain");
    assert_eq!(ToolOutput::default().to_text(), "");
}

#[test]
fn effects_read_back_whether_from_text_or_from_json() {
    let effects = [
        ToolEffect::FileChange(FileChange {
            path: "src/lib.rs".into(),
            kind: ChangeKind::Modified,
            diff: "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n".into(),
        }),
        ToolEffect::Command(CommandRun {
            command: vec!["cargo".into(), "test".into()],
            exit_code: Some(101),
            stdout: "running 1 test\n".into(),
            stderr: "error: test failed\n".into(),
            truncated: false,
        }),
        ToolEffect::Plan(PlanUpdate {
            explanation: Some("Tests first.".into()),
            steps: vec![
                PlanStep {
                    text: "Write the test".into(),
                    status: StepStatus::Completed,
                },
                PlanStep {
                    text: "Fix the bug".into(),
                    status: StepStatus::InProgress,
                },
            ],
        }),
    ];
    for effect in effects {
        let stored = serde_json::to_value(&effect).unwrap();
        assert_eq!(stored["type"], effect.name());
        assert_eq!(
            serde_json::from_value::<ToolEffect>(stored.clone()).unwrap(),
            effect
        );
        let text = stored.to_string();
        assert_eq!(serde_json::from_str::<ToolEffect>(&text).unwrap(), effect);
    }
}

#[test]
fn a_command_stopped_before_it_exited_has_no_exit_code() {
    let stopped: ToolEffect = serde_json::from_value(json!({
        "type": "command",
        "command": ["sleep", "999"],
        "exit_code": null,
        "stdout": "",
        "stderr": "",
    }))
    .unwrap();
    let ToolEffect::Command(run) = &stopped else {
        panic!("a command: {stopped:?}");
    };
    assert_eq!(run.exit_code, None);
    assert!(!run.truncated);
    let stored = serde_json::to_value(&stopped).unwrap();
    assert_eq!(stored["exit_code"], Value::Null);
    assert!(stored.get("truncated").is_none());
}
