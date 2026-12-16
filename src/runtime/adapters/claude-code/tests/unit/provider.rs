use super::*;
use crate::stream::{Parser, Step};
use syzygy_runtime_contracts::{
    OutputChannel, OutputDelta,
    model::{
        ErrorKind, Frame, FunctionTool, ModelReply, Tool, ToolInput, ToolNamespace, ToolOutput,
        ToolResult,
    },
};

fn research_tools() -> [ToolNamespace; 1] {
    [ToolNamespace {
        name: "research".into(),
        description: "Read retained research results".into(),
        tools: vec![Tool::Function(FunctionTool {
            name: "read_trial".into(),
            description: "Read a trial result".into(),
            strict: false,
            parameters: json!({"type":"object","properties":{"trial":{"type":"string"}},
                "required":["trial"],"additionalProperties":false}),
        })],
    }]
}

fn context(connection: &str, tools: &[ToolNamespace]) -> Context {
    Context {
        connection: connection.into(),
        model: "claude-sonnet-4-6".into(),
        catalog: Catalog::new(tools).unwrap(),
    }
}

/// Feed CLI frames until the parser completes a native message.
fn parse(frames: &[Value], mut emit: impl FnMut(OutputDelta)) -> Result<Value, ProviderError> {
    let mut parser = Parser::default();
    for frame in frames {
        match parser.feed(frame)? {
            Some(Step::Delta(delta)) => emit(delta),
            Some(Step::Message(message)) => return Ok(message),
            None => {}
        }
    }
    Err(ProviderError::transient("the response ended early"))
}

#[test]
fn subscription_binding_uses_account_and_organization() {
    let mut status = json!({"loggedIn":true,"authMethod":"claude.ai","orgId":"a","email":"ME@example.com","subscriptionType":"pro"});
    let first = scope(&status).unwrap();
    status["subscriptionType"] = "max".into();
    status["email"] = "me@example.com".into();
    assert_eq!(scope(&status).unwrap(), first);
    status["orgId"] = "b".into();
    assert_ne!(scope(&status).unwrap(), first);
    status["authMethod"] = "api_key".into();
    assert_eq!(scope(&status).unwrap_err().kind, ErrorKind::Auth);
    assert!(scope(&json!({"loggedIn":true, "authMethod":"claude.ai"})).is_err());
}

#[test]
fn projects_captured_claude_code_messages_and_deltas() {
    let fixture: Value = serde_json::from_str(include_str!("../claude_wire.json")).unwrap();
    let context = context("fixture", &research_tools());
    let mut replies = Vec::new();
    let mut text = Vec::new();
    let mut reasoning = Vec::new();
    for frames in fixture["cli_frames"].as_array().unwrap() {
        let message = parse(frames.as_array().unwrap(), |delta| match delta.channel {
            OutputChannel::Text => text.push(delta.text),
            OutputChannel::Reasoning => reasoning.push(delta.text),
        })
        .unwrap();
        replies.push(context.reply(message).unwrap());
    }
    let wire = &fixture["requests"][1]["body"]["messages"];
    assert_eq!(reasoning.concat(), "Look up the trial.");
    assert_eq!(replies[0].replay["message"]["content"], wire[1]["content"]);
    let usage = replies[0].usage.as_deref().unwrap();
    assert_eq!(
        (usage.input_tokens, usage.output_tokens),
        (Some(20), Some(8))
    );
    assert_eq!(
        replies[0].calls[0].call_id,
        wire[2]["content"][0]["tool_use_id"]
    );
    assert_eq!(json!(text), fixture["text_deltas"]);
    assert_eq!(replies[1].text, text.concat());
}

#[test]
fn incomplete_response_cannot_authorize_a_call() {
    let mut frames = vec![
        json!({"type":"stream_event","event":{"type":"message_start","message":{"role":"assistant","id":"m","usage":{"input_tokens":8,"cache_read_input_tokens":3}}}}),
        json!({"type":"stream_event","event":{"type":"content_block_start","index":0}}),
        json!({"type":"assistant","message":{"id":"m","content":[{"type":"tool_use","id":"c","name":"tool","input":{}}]}}),
        json!({"type":"stream_event","event":{"type":"message_stop"}}),
    ];
    assert!(parse(&frames, |_| {}).is_err());
    frames.insert(
        3,
        json!({"type":"stream_event","event":{"type":"content_block_stop","index":0}}),
    );
    assert!(parse(&frames, |_| {}).is_err());
    for (reason, kind) in [
        ("max_tokens", ErrorKind::Truncated),
        ("refusal", ErrorKind::Filtered),
        ("other", ErrorKind::Rejected),
    ] {
        frames.insert(
            4,
            json!({"type":"stream_event","event":{"type":"message_delta",
            "delta":{"stop_reason":reason}, "usage":{"output_tokens":5}}}),
        );
        let error = parse(&frames, |_| {}).unwrap_err();
        assert_eq!(error.kind, kind);
        let usage = error.usage.unwrap();
        assert_eq!(usage.total_tokens, Some(16));
        assert_eq!(usage.cached_input_tokens, Some(3));
        assert_eq!(error.evidence["message"]["stop_reason"], reason);
        assert_eq!(error.evidence["message"]["usage"]["input_tokens"], 8);
        frames.remove(4);
    }
}

#[test]
fn usage_survives_a_cli_failure_without_an_assistant_message() {
    let error = parse(
        &[json!({"type":"result","result":"unavailable","usage":{"output_tokens":3}})],
        |_| {},
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Rejected);
    assert_eq!(error.usage.unwrap().output_tokens, Some(3));
}

#[test]
fn replay_validates_native_blocks_and_tool_results() {
    let fixture = context("fixture", &research_tools());
    let other_account = context("other", &research_tools());
    // A later request may advertise other tools, or none.
    let without_tools = context("fixture", &[]);
    let dir = tempfile::tempdir().unwrap();
    let message = json!({"id":"msg_1","type":"message","role":"assistant","stop_reason":"tool_use","content":[
        {"type":"thinking","thinking":"Look up the trial","signature":"fixture"},
        {"type":"tool_use","name":"mcp__research__read_trial","id":"toolu_fixture","input":{"trial":"trial-7"}}]});
    let reply = fixture.reply(message.clone()).unwrap();
    assert!(without_tools.reply(message.clone()).is_err());
    let mut history = vec![
        ModelItem::User("Read the trial".into()),
        ModelItem::Assistant {
            reply,
            results: vec![ToolResult {
                call_id: "toolu_fixture".into(),
                output: ToolOutput::Text("passed".into()),
            }],
        },
    ];
    let input = fixture
        .input(&history, Some("Answer briefly."), dir.path())
        .unwrap();
    assert!(input.prompt.is_none());
    assert_eq!(input.system, "Answer briefly.");
    let records = std::fs::read_to_string(input.transcript.unwrap()).unwrap();
    let records: Vec<Value> = records
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records[1]["message"], message);
    assert_eq!(
        records[2]["message"]["content"][0]["tool_use_id"],
        "toolu_fixture"
    );

    let replayed = without_tools.input(&history, None, dir.path()).unwrap();
    let replayed = std::fs::read_to_string(replayed.transcript.unwrap()).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(replayed.lines().nth(1).unwrap()).unwrap()["message"],
        message
    );

    assert_eq!(
        other_account
            .input(&history, None, dir.path())
            .err()
            .unwrap()
            .kind,
        ErrorKind::Auth
    );
    let ModelItem::Assistant { reply, .. } = &mut history[1] else {
        unreachable!()
    };
    reply.calls[0].call_id = "changed".into();
    assert!(fixture.input(&history, None, dir.path()).is_err());
    let ModelItem::Assistant { reply, .. } = &mut history[1] else {
        unreachable!()
    };
    reply.calls[0].call_id = "toolu_fixture".into();
    reply.calls[0].name = "read_other_trial".into();
    assert!(without_tools.input(&history, None, dir.path()).is_err());
}

/// Drain one response into its reply and its streamed text.
fn complete(
    provider: &ClaudeCode,
    history: &[ModelItem],
    options: &RequestOptions,
) -> Result<(ModelReply, Vec<String>), ProviderError> {
    let mut text = Vec::new();
    for frame in provider.stream(history, options)? {
        match frame? {
            Frame::Delta(delta) if delta.channel == OutputChannel::Text => text.push(delta.text),
            Frame::Delta(_) => {}
            Frame::Completed(reply) => return Ok((reply, text)),
        }
    }
    Err(ProviderError::transient("the response ended early"))
}

// The capture harness starts an isolated reference endpoint and provides a
// pinned executable. Never use this entry point with an interactive account.
#[test]
#[ignore = "run via tests/capture_claude.py --check"]
fn wire_exchange() {
    let base = std::env::var("ANTHROPIC_BASE_URL").unwrap();
    assert!(
        base.strip_prefix("http://127.0.0.1:")
            .is_some_and(|port| port.trim_end_matches('/').parse::<u16>().is_ok())
    );
    let mut history = vec![ModelItem::User("Read the result for trial-7.".into())];
    let connect = || ClaudeCode::new("claude-sonnet-4-6").unwrap();
    let options = RequestOptions {
        instructions: Some("Use the research tools for trial results.".into()),
        tools: research_tools().into(),
        reasoning_effort: Some("medium".into()),
        ..RequestOptions::default()
    };
    let expected = scope(&json!({"loggedIn":true,"authMethod":"claude.ai",
        "orgId":"1b3a9795-ad61-4052-96e2-ee40e5193e4c","email":"fixture@example.invalid"}))
    .unwrap();
    let first = connect();
    assert_eq!(first.connection(), expected);
    let (reply, _) = complete(&first, &history, &options).unwrap();
    assert_eq!(reply.calls.len(), 1);
    let call = &reply.calls[0];
    assert_eq!(call.namespace.as_deref(), Some("research"));
    assert_eq!(call.name, "read_trial");
    assert_eq!(call.call_id, "toolu_fixture");
    let ToolInput::Function { arguments } = &call.input else {
        panic!("unexpected tool input")
    };
    assert_eq!(
        serde_json::from_str::<Value>(arguments).unwrap(),
        json!({"trial":"trial-7"})
    );
    history.push(ModelItem::Assistant {
        reply,
        results: vec![ToolResult {
            call_id: "toolu_fixture".into(),
            output: ToolOutput::Text(r#"{"passed":true}"#.into()),
        }],
    });
    let (final_reply, deltas) = complete(&connect(), &history, &options).unwrap();
    assert!(final_reply.calls.is_empty());
    assert_eq!(final_reply.text, "Trial seven passed.");
    assert_eq!(deltas, ["Trial seven ", "passed."]);
}
