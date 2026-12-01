//! The checks every provider's completed reply and replay evidence pass.

use serde_json::{Map, Value, json};
use syzygy_runtime_contracts::{
    OutputChannel, OutputDelta,
    model::{
        Capabilities, ErrorKind, Frame, FunctionTool, ModelItem, ModelReply, ProviderError,
        ReplayScope, Tool, ToolCall, ToolInput, ToolNamespace, ToolOutput, ToolResult,
        checked_stream, settled_calls,
    },
};

fn call(call_id: &str, arguments: &str) -> ToolCall {
    ToolCall {
        call_id: call_id.into(),
        namespace: Some("workspace".into()),
        name: "read".into(),
        input: ToolInput::Function {
            arguments: arguments.into(),
        },
    }
}

fn reply(id: &str, calls: Vec<ToolCall>) -> ModelReply {
    ModelReply {
        id: id.into(),
        text: String::new(),
        calls,
        replay: Value::Null,
    }
}

fn delta() -> Result<Frame, ProviderError> {
    Ok(Frame::Delta(OutputDelta {
        channel: OutputChannel::Text,
        text: "partial".into(),
    }))
}

fn outcomes(
    history: &[ModelItem],
    frames: Vec<Result<Frame, ProviderError>>,
) -> Vec<Result<Frame, ProviderError>> {
    checked_stream(history, frames.into_iter()).collect()
}

#[test]
fn completed_replies_need_fresh_call_identities_and_object_arguments() {
    let history = [ModelItem::Assistant {
        reply: reply("r1", vec![call("used", "{}")]),
        results: Vec::new(),
    }];
    for invalid in [
        reply("r2", vec![call("used", "{}")]),
        reply("r2", vec![call("a", "{}"), call("a", "{}")]),
        reply("r2", vec![call("a", "[1]")]),
        reply(" ", Vec::new()),
    ] {
        let checked = outcomes(&history, vec![delta(), Ok(Frame::Completed(invalid))]);
        assert!(matches!(checked[0], Ok(Frame::Delta(_))));
        assert_eq!(checked[1].as_ref().unwrap_err().kind, ErrorKind::Invalid);
    }
    let valid = reply("r2", vec![call("fresh", r#"{"path":"a.rs"}"#)]);
    let checked = outcomes(&history, vec![Ok(Frame::Completed(valid.clone()))]);
    assert_eq!(checked, [Ok(Frame::Completed(valid))]);
}

#[test]
fn a_checked_stream_ends_after_its_reply_or_first_error() {
    let after_reply = outcomes(
        &[],
        vec![Ok(Frame::Completed(reply("r1", Vec::new()))), delta()],
    );
    assert_eq!(after_reply.len(), 1);
    let after_error = outcomes(&[], vec![Err(ProviderError::transient("reset")), delta()]);
    assert_eq!(after_error.len(), 1);
}

#[test]
fn replay_evidence_opens_only_for_its_provider_model_and_connection() {
    let scope = ReplayScope {
        provider: "example",
        model: "model-a",
        connection: "account-1",
    };
    let sealed = scope.seal(Map::from_iter([("id".to_owned(), json!("r1"))]));
    assert_eq!(scope.open(&sealed).unwrap()["id"], "r1");
    let other_account = ReplayScope {
        connection: "account-2",
        ..scope
    };
    assert_eq!(
        other_account.open(&sealed).unwrap_err().kind,
        ErrorKind::Auth
    );
    let other_model = ReplayScope {
        model: "model-b",
        ..scope
    };
    assert_eq!(
        other_model.open(&sealed).unwrap_err().kind,
        ErrorKind::Invalid
    );
    assert!(scope.open(&Value::Null).is_err());
}

#[test]
fn settled_results_pair_with_their_calls_in_order() {
    let settled = reply("r1", vec![call("a", "{}"), call("b", "{}")]);
    let result = |call_id: &str| ToolResult {
        call_id: call_id.into(),
        output: ToolOutput::Text("ok".into()),
    };
    let results = [result("a"), result("b")];
    let pairs = settled_calls(&settled, &results).unwrap();
    assert_eq!(pairs[1].0.call_id, pairs[1].1.call_id);
    assert!(settled_calls(&settled, &[result("b"), result("a")]).is_err());
    assert!(settled_calls(&settled, &[result("a")]).is_err());
}

#[test]
fn capabilities_reject_tools_a_provider_cannot_advertise() {
    let catalogue = |tool: Tool| {
        vec![ToolNamespace {
            name: "workspace".into(),
            description: String::new(),
            tools: vec![tool],
        }]
    };
    let function = catalogue(Tool::Function(FunctionTool {
        name: "read".into(),
        description: String::new(),
        parameters: json!({"type":"object"}),
        strict: false,
    }));
    let custom = catalogue(Tool::Custom {
        name: "patch".into(),
        description: String::new(),
        format: None,
    });
    let functions_only = Capabilities::default();
    let with_custom = Capabilities { custom_tools: true };
    assert!(functions_only.check(&function).is_ok());
    assert_eq!(
        functions_only.check(&custom).unwrap_err().kind,
        ErrorKind::Invalid
    );
    assert!(with_custom.check(&custom).is_ok());
}
