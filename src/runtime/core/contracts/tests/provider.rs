//! The checks every provider's completed reply and replay evidence pass.

use serde_json::{Map, Value, json};
use syzygy_runtime_contracts::{
    OutputChannel, OutputDelta,
    model::{
        ErrorKind, Frame, FunctionTool, ModelItem, ModelReply, OutputFormat, ProviderError,
        ProviderOutcome, ReplayScope, RequestOptions, Support, TokenUsage, Tool, ToolCall,
        ToolChoice, ToolInput, ToolNamespace, ToolOutput, ToolResult, checked_stream,
        settled_calls,
    },
};

fn call(call_id: &str, arguments: &str) -> ToolCall {
    ToolCall {
        assignment: None,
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
        usage: None,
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
fn completed_replies_need_an_identity_and_fresh_call_identities() {
    let history = [ModelItem::Assistant {
        reply: reply("r1", vec![call("used", "{}")]),
        results: Vec::new(),
    }];
    for invalid in [
        reply("r2", vec![call("used", "{}")]),
        reply("r2", vec![call("a", "{}"), call("a", "{}")]),
        reply(" ", Vec::new()),
    ] {
        let checked = outcomes(&history, vec![delta(), Ok(Frame::Completed(invalid))]);
        assert!(matches!(checked[0], Ok(Frame::Delta(_))));
        assert_eq!(checked[1].as_ref().unwrap_err().kind, ErrorKind::Invalid);
    }
    // Arguments reach the tool layer as the model wrote them, malformed or
    // not, so it can report the problem back to the model.
    let valid = reply(
        "r2",
        vec![
            call("fresh", r#"{"path":"a.rs"}"#),
            call("list", "[1]"),
            call("cut", r#"{"path":"#),
        ],
    );
    let checked = outcomes(&history, vec![Ok(Frame::Completed(valid.clone()))]);
    assert_eq!(checked, [Ok(Frame::Completed(valid))]);
}

#[test]
fn a_lost_connection_is_transient_and_says_its_outcome_is_unknown() {
    let lost = ProviderError::disconnected("connection reset");
    assert!(lost.is_transient() && lost.disconnected);
    assert!(!ProviderError::transient("rate limited").disconnected);
    assert_eq!(lost.status, None);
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
        output: ToolOutput::text("ok"),
    };
    let results = [result("a"), result("b")];
    let pairs = settled_calls(&settled, &results).unwrap();
    assert_eq!(pairs[1].0.call_id, pairs[1].1.call_id);
    assert!(settled_calls(&settled, &[result("b"), result("a")]).is_err());
    assert!(settled_calls(&settled, &[result("a")]).is_err());
}

#[test]
fn capabilities_reject_options_a_provider_cannot_honour() {
    let catalogue = |tool: Tool| RequestOptions {
        tools: vec![ToolNamespace {
            name: "workspace".into(),
            description: String::new(),
            tools: vec![tool],
        }],
        ..RequestOptions::default()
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
    let restricted = RequestOptions {
        tool_choice: ToolChoice::None,
        ..RequestOptions::default()
    };
    let limited = RequestOptions {
        max_output_tokens: Some(512),
        ..RequestOptions::default()
    };
    let json_only = RequestOptions {
        output_format: Some(OutputFormat::JsonObject),
        ..RequestOptions::default()
    };
    let plain_text = RequestOptions {
        output_format: Some(OutputFormat::Text),
        ..RequestOptions::default()
    };
    let basic = Support::default();
    for supported in [&function, &plain_text, &RequestOptions::default()] {
        assert!(basic.check(supported).is_ok());
    }
    for unsupported in [&custom, &restricted, &limited, &json_only] {
        assert_eq!(
            basic.check(unsupported).unwrap_err().kind,
            ErrorKind::Invalid
        );
    }
    let schema_only = Support {
        json_output: true,
        ..Support::basic()
    };
    assert_eq!(
        schema_only.check(&json_only).unwrap_err().kind,
        ErrorKind::Invalid
    );
    let full = Support {
        freeform_tools: true,
        tool_choice: true,
        max_output_tokens: true,
        json_output: true,
        json_object: true,
        ..Support::basic()
    };
    for options in [&custom, &restricted, &limited, &json_only] {
        assert!(full.check(options).is_ok());
    }
}

#[test]
fn silent_completions_keep_their_accounting_and_cannot_erase_visible_text() {
    let usage = TokenUsage {
        input_tokens: Some(4),
        output_tokens: Some(0),
        ..TokenUsage::default()
    }
    .normalized();
    let replay = json!({"id":"silent"});
    let mut silent = reply("silent", Vec::new());
    silent.usage = usage.map(Box::new);
    silent.replay = replay.clone();
    let completed = Ok(Frame::Completed(silent.clone()));
    assert_eq!(outcomes(&[], vec![completed.clone(), delta()]), [completed]);

    let mut invalid = silent.clone();
    invalid.id.clear();
    for (frames, kind) in [
        (vec![Ok(Frame::Completed(invalid))], ErrorKind::Invalid),
        (
            vec![delta(), Ok(Frame::Completed(silent))],
            ErrorKind::Empty,
        ),
    ] {
        let checked = outcomes(&[], frames);
        let failure = checked.last().unwrap().as_ref().unwrap_err();
        assert_eq!(failure.kind, kind);
        assert_eq!(failure.outcome(), ProviderOutcome::Failed);
        assert_eq!(failure.usage.as_deref(), usage.as_ref());
        assert_eq!(*failure.evidence, replay);
    }
}

#[test]
fn terminal_outcomes_separate_filtering_from_output_limits() {
    let filtered = ProviderError::filtered("held");
    let truncated = ProviderError::truncated("limit");
    assert_eq!(filtered.outcome(), ProviderOutcome::Filtered);
    assert!(!filtered.is_transient());
    assert_eq!(truncated.outcome(), ProviderOutcome::Truncated);
    assert!(truncated.is_transient());
    assert_eq!(
        serde_json::to_value(filtered.outcome()).unwrap(),
        "filtered"
    );
    assert_eq!(
        serde_json::to_value(truncated.outcome()).unwrap(),
        "truncated"
    );
}

#[test]
fn accounting_is_optional_for_old_replies_and_keeps_explicit_zero() {
    let old = json!({"id":"r","text":"ok","calls":[],"replay":null});
    let mut reply: ModelReply = serde_json::from_value(old.clone()).unwrap();
    assert!(reply.usage.is_none());
    assert_eq!(serde_json::to_value(&reply).unwrap(), old);
    reply.usage = Some(Box::new(TokenUsage {
        output_tokens: Some(0),
        ..TokenUsage::default()
    }));
    assert_eq!(
        serde_json::to_value(&reply).unwrap()["usage"],
        json!({"output_tokens":0})
    );
}

#[test]
fn a_changed_contract_fails_before_preparation_or_delivery() {
    use syzygy_runtime_contracts::model::{
        Account, Body, Codec, EventStream, Prepared, ProviderModel, SessionCodec, Transport,
        WireContract,
    };
    struct Mock;
    impl Transport for Mock {
        fn connection(&self) -> &str {
            "mock"
        }
        fn support(&self) -> Support {
            Support::default()
        }
        fn codec(&self) -> Box<dyn Codec + '_> {
            Box::new(SessionCodec(Some(WireContract::new("mock", 2))))
        }
        fn prepare(&self, _: &Prepared<'_>) -> Result<(), ProviderError> {
            panic!("uploads must not start")
        }
        fn send(&self, _: Body, _: &Account) -> Result<EventStream, ProviderError> {
            panic!("delivery must not start")
        }
    }
    for contract in [
        None,
        Some(WireContract::new("mock", 1)),
        Some(WireContract::new("other", 2)),
    ] {
        let options = RequestOptions {
            provider_model: Some(
                ProviderModel {
                    model: "mock".into(),
                    id: "mock".into(),
                    wire: Mock.wire(),
                    contract,
                    support: Mock.support(),
                }
                .into(),
            ),
            ..Default::default()
        };
        assert!(Mock.request(&[ModelItem::user("hello")], &options).is_err());
    }
    assert!(WireContract::accepts(
        Some(&WireContract::new("mock", 1)),
        None
    ));
}
