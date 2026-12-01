use super::*;
use syzygy_runtime_contracts::{
    OutputChannel,
    model::{FunctionTool, Tool, ToolInput, ToolOutput, ToolResult},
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

fn provider() -> ClaudeCode {
    ClaudeCode {
        scope: "fixture".into(),
        model: "claude-sonnet-4-6".into(),
        catalog: Catalog::new(&research_tools()).unwrap(),
        instructions: String::new(),
        effort: None,
    }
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
    assert!(scope(&status).is_err());
    assert!(scope(&json!({"loggedIn":true, "authMethod":"claude.ai"})).is_err());
}

#[test]
fn projects_captured_claude_code_messages_and_deltas() {
    let fixture: Value = serde_json::from_str(include_str!("../tests/claude_wire.json")).unwrap();
    let provider = provider();
    let mut replies = Vec::new();
    let mut text = Vec::new();
    let mut reasoning = Vec::new();
    for frames in fixture["cli_frames"].as_array().unwrap() {
        let lines = frames
            .as_array()
            .unwrap()
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let message = stream::message(lines.as_bytes(), &mut |delta| match delta.channel {
            OutputChannel::Text => text.push(delta.text),
            OutputChannel::Reasoning => reasoning.push(delta.text),
        })
        .unwrap();
        replies.push(provider.reply(message).unwrap());
    }
    let wire = &fixture["requests"][1]["body"]["messages"];
    assert_eq!(reasoning.concat(), "Look up the trial.");
    assert_eq!(replies[0].replay["message"]["content"], wire[1]["content"]);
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
        json!({"type":"stream_event","event":{"type":"message_start","message":{"role":"assistant","id":"m"}}}),
        json!({"type":"stream_event","event":{"type":"content_block_start","index":0}}),
        json!({"type":"assistant","message":{"id":"m","content":[{"type":"tool_use","id":"c","name":"tool","input":{}}]}}),
        json!({"type":"stream_event","event":{"type":"message_stop"}}),
    ];
    let parse = |frames: &[Value]| {
        let lines = frames
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        stream::message(lines.as_bytes(), &mut |_| {})
    };
    assert!(parse(&frames).is_err());
    frames.insert(
        3,
        json!({"type":"stream_event","event":{"type":"content_block_stop","index":0}}),
    );
    assert!(parse(&frames).is_err());
    frames.insert(4, json!({"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}}));
    assert!(parse(&frames).is_err());
}

#[test]
fn replay_validates_native_blocks_and_tool_results() {
    let mut provider = provider();
    let dir = tempfile::tempdir().unwrap();
    let message = json!({"id":"msg_1","type":"message","role":"assistant","stop_reason":"tool_use","content":[
        {"type":"thinking","thinking":"Look up the trial","signature":"fixture"},
        {"type":"tool_use","name":"mcp__research__read_trial","id":"toolu_fixture","input":{"trial":"trial-7"}}]});
    let reply = provider.reply(message.clone()).unwrap();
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
    let input = provider.input(&history, dir.path()).unwrap();
    assert!(input.prompt.is_none());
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

    provider.scope = "other".into();
    assert!(provider.input(&history, dir.path()).is_err());
    provider.scope = "fixture".into();
    let ModelItem::Assistant { reply, .. } = &mut history[1] else {
        unreachable!()
    };
    reply.calls[0].call_id = "changed".into();
    assert!(provider.input(&history, dir.path()).is_err());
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
    let binding = ClaudeCode::subscription_scope().unwrap();
    assert_eq!(
        binding,
        scope(&json!({"loggedIn":true,"authMethod":"claude.ai",
        "orgId":"1b3a9795-ad61-4052-96e2-ee40e5193e4c","email":"fixture@example.invalid"}))
        .unwrap()
    );
    let connect = || {
        ClaudeCode::new(
            &binding,
            "claude-sonnet-4-6",
            &research_tools(),
            "Use the research tools for trial results.",
            Some("medium"),
        )
        .unwrap()
    };
    let reply = connect().respond(&history, &mut |_| {}).unwrap();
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
    let mut deltas = Vec::new();
    let final_reply = connect()
        .respond(&history, &mut |delta| {
            if delta.channel == OutputChannel::Text {
                deltas.push(delta.text);
            }
        })
        .unwrap();
    assert!(final_reply.calls.is_empty());
    assert_eq!(final_reply.text, "Trial seven passed.");
    assert_eq!(deltas, ["Trial seven ", "passed."]);
}
