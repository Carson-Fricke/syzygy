use super::*;
use serde_json::json;
use std::{net::TcpListener, sync::Arc, thread};
use syzygy_runtime_contracts::{
    OutputChannel, OutputDelta,
    model::{
        ErrorKind, FileReader, FunctionTool, ModelReply, OutputFormat, Part, ReplayScope, Tool,
        ToolCall, ToolChoice, ToolInput, ToolNamespace, ToolOutput, ToolResult,
    },
};
use tiny_http::{Header, Request, Server};

#[path = "compare.rs"]
mod compare;
fn presentation() -> syzygy_runtime_contracts::model::Presentation {
    syzygy_runtime_contracts::model::Presentation {
        turn_notes: true,
        cache_last_turn: true,
        omit_thinking: true,
        sorted_tools: true,
        namespace_prefix: "mcp__".into(),
        compact_text: true,
        use_model_defaults: true,
        ..Default::default()
    }
}

fn with_cache_and_binding(mut captured: Value) -> Value {
    assert!(captured.get("cache_control").is_none());
    assert!(captured["thinking"].get("block_binding").is_none());
    captured["cache_control"] = json!({"type":"ephemeral"});
    captured["thinking"]["block_binding"] = json!({"prefix_mismatch_behavior":"drop_block"});
    captured
}

const MODEL: &str = "claude-opus-5-5";

/// The capture of Claude Code 2.1.333 talking to a mock Messages server,
/// with its MCP tool name replaced by this adapter's wire name.
fn fixture() -> Value {
    let mut capture: Value =
        serde_json::from_str(include_str!("../claude_code_wire.json")).unwrap();
    // Change tool identifiers only. A tool argument or a message containing
    // the same string must survive the round trip verbatim.
    let rename = |block: &mut Value| {
        if block["name"] == "mcp__research__read_trial" {
            block["name"] = "research__read_trial".into();
        }
    };
    for request in capture["requests"].as_array_mut().unwrap() {
        let body = &mut request["body"];
        for tool in body["tools"].as_array_mut().unwrap() {
            rename(tool);
        }
        for message in body["messages"].as_array_mut().unwrap() {
            for block in message["content"].as_array_mut().unwrap() {
                if block["type"] == "tool_use" {
                    rename(block);
                }
            }
        }
    }
    for event in capture["streams"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .flat_map(|s| s.as_array_mut().unwrap())
    {
        if event["content_block"]["type"] == "tool_use" {
            rename(&mut event["content_block"]);
        }
    }
    capture
}

fn research() -> Vec<ToolNamespace> {
    vec![ToolNamespace {
        name: "research".into(),
        description: "Research".into(),
        tools: vec![Tool::Function(FunctionTool {
            name: "read_trial".into(),
            description: "Read a trial result".into(),
            parameters: json!({"type":"object","properties":{"trial":{"type":"string"}},
                "required":["trial"],"additionalProperties":false}),
            strict: true,
        })],
    }]
}

fn options() -> RequestOptions {
    RequestOptions {
        instructions: Some("Use the research tools for trial results.".into()),
        tools: research(),
        reasoning_effort: Some("medium".into()),
        ..RequestOptions::default()
    }
}

fn prepare(history: &[ModelItem], options: &RequestOptions) -> Result<Value, ProviderError> {
    request_body(MODEL, "fixture", &Settings::default(), history, options)
}

fn catalog(connection: &str) -> Catalog {
    let history = [ModelItem::user("Hi")];
    let settings = Settings::default();
    let sources = wire::Sources {
        files: None,
        connection,
        until: 0,
        audit: true,
    };
    wire::prepare(
        MODEL,
        settings.format(MODEL, false),
        &history,
        &options(),
        &sources,
    )
    .unwrap()
    .0
}

/// Read one response's events as the provider's stream does.
fn read(
    catalog: &Catalog,
    events: &[Value],
    mut output: impl FnMut(OutputDelta),
) -> Result<ModelReply, ProviderError> {
    let mut assembler = Assembler::default();
    for event in events {
        match assembler.push(event) {
            Ok(Step::Failed) => {
                return Err(
                    catalog.failure(stream::stream_error(&event["error"]), assembler.partial())
                );
            }
            Ok(Step::Nothing) => {}
            Ok(Step::Delta(delta)) => output(delta),
            Ok(Step::Message(message)) => return catalog.reply(message),
            Err(error) => return Err(catalog.failure(error, assembler.partial())),
        }
    }
    let ended = ProviderError::transient("the stream ended early");
    Err(catalog.failure(ended, assembler.partial()))
}

/// The first captured reply, which calls `read_trial`, and its result.
fn first_turn() -> (ModelReply, Vec<ToolResult>) {
    let fixture = fixture();
    let reply = read(
        &catalog("fixture"),
        fixture["streams"][0].as_array().unwrap(),
        |_| {},
    )
    .unwrap();
    let results = trial_results(&reply);
    (reply, results)
}

fn trial_results(reply: &ModelReply) -> Vec<ToolResult> {
    let [call] = reply.calls.as_slice() else {
        panic!("expected one trial lookup")
    };
    assert_eq!(call.namespace.as_deref(), Some("research"));
    assert_eq!(call.name, "read_trial");
    assert_eq!(
        call.input,
        ToolInput::Function {
            arguments: r#"{"trial":"trial-7"}"#.into()
        }
    );
    vec![ToolResult {
        call_id: call.call_id.clone(),
        output: ToolOutput::text("{\"passed\":true}\n"),
    }]
}

fn opening() -> ModelItem {
    ModelItem::user("Read the result for trial-7.")
}

#[test]
fn profile_replays_raw_mcp_names_and_moves_the_cache_boundary_for_a_summary() {
    let capture: Value = serde_json::from_str(include_str!("../claude_code_wire.json")).unwrap();
    let mut options = RequestOptions {
        context_management: true,
        presentation: presentation(),
        ..options()
    };
    let sources = wire::Sources {
        files: None,
        connection: "fixture",
        until: 0,
        audit: true,
    };
    let (catalog, body) = wire::prepare(
        MODEL,
        Settings::default().format(MODEL, false),
        &[opening()],
        &options,
        &sources,
    )
    .unwrap();
    assert_eq!(body["tools"][0]["name"], "mcp__research__read_trial");
    let reply = read(&catalog, capture["streams"][0].as_array().unwrap(), |_| {}).unwrap();
    let results = trial_results(&reply);
    let mut history = vec![opening(), ModelItem::Assistant { reply, results }];
    let body = prepare(&history, &options).unwrap();
    let index = body["messages"][1]["content"].as_array().unwrap().len() - 1;
    assert_eq!(
        body["messages"][1]["content"][index]["name"],
        "mcp__research__read_trial"
    );
    assert_eq!(
        body["messages"][2]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    history.push(ModelItem::user("Summarize."));
    options.summarizing = true;
    let summary = prepare(&history, &options).unwrap();
    assert_eq!(
        summary["messages"][1]["content"][index]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(summary["messages"][2]["content"][1]["text"], "Summarize.");
    assert!(!summary["messages"][2].to_string().contains("cache_control"));
}

#[test]
fn isolated_subscription_web_search_uses_supported_thinking_options() {
    let options = RequestOptions {
        provider_tools: vec![syzygy_runtime_contracts::model::ProviderTool::WebSearch {
            allowed_domains: vec!["example.org".into()],
            blocked_domains: vec![],
        }],
        ..Default::default()
    };
    let (server, claude) = subscription_server_for("claude-opus-5-6");
    let peer = thread::spawn(move || {
        let (request, body) = receive(&server);
        let capture = fixture();
        let answer = capture["streams"].as_array().unwrap().last().unwrap();
        respond(
            request,
            200,
            &[("Content-Type", "text/event-stream")],
            events(answer.as_array().unwrap()),
        );
        body
    });
    let reply = complete_with(&claude, &[ModelItem::user("Find trial seven")], &options).unwrap();
    assert_eq!(reply.text, "Trial seven passed.");
    let body = peer.join().unwrap();
    assert_eq!(
        body["thinking"],
        json!({"type":"adaptive","display":"omitted"})
    );
    assert_eq!(body["tools"][0]["name"], "web_search");
    assert_eq!(body["tools"][0]["allowed_domains"], json!(["example.org"]));
    assert!(body.get("context_management").is_none());
    let api = prepare(&[opening()], &options).unwrap();
    assert_eq!(api["thinking"]["display"], "updates");
}

#[test]
fn context_management_alone_does_not_switch_the_rest_of_the_request() {
    let mut settings = options();
    let expected = prepare(&[opening()], &settings).unwrap();
    settings.context_management = true;
    let mut actual = prepare(&[opening()], &settings).unwrap();
    assert!(
        actual
            .as_object_mut()
            .unwrap()
            .remove("context_management")
            .is_some()
    );
    assert_eq!(actual, expected);
}

#[test]
fn every_request_is_cached_and_keeps_replayed_thinking_usable() {
    let body = prepare(&[opening()], &options()).unwrap();
    assert_eq!(body["cache_control"], json!({"type":"ephemeral"}));
    assert_eq!(
        body["system"][0]["cache_control"],
        json!({"type":"ephemeral"})
    );
    let mut claude_code = options();
    claude_code.context_management = true;
    claude_code.presentation = presentation();
    let claude_code = prepare(&[opening()], &claude_code).unwrap();
    assert_eq!(claude_code["thinking"]["display"], "omitted");
    assert!(claude_code.get("cache_control").is_none());
    assert!(claude_code["thinking"].get("block_binding").is_none());
    {
        let request = &body;
        assert_eq!(
            request["thinking"]["block_binding"]["prefix_mismatch_behavior"],
            "drop_block"
        );
    }
    assert_eq!(body["max_tokens"], DEFAULT_MAX_TOKENS);
    for absent in ["temperature", "top_p", "top_k", "tool_choice"] {
        assert!(body.get(absent).is_none(), "{absent}");
    }
    // Claude Code sends no `strict`: the engine checks arguments itself.
    assert!(body["tools"][0].get("strict").is_none());
}

#[test]
fn comparison_reports_early_and_late_changes_including_missing_and_null_fields() {
    let mut changes = Vec::new();
    compare::differences(
        "request 1",
        &json!({"model":"a"}),
        &json!({"model":"b"}),
        &mut changes,
    );
    compare::differences(
        "request 2",
        &json!({"tools":["A","B"],"old":null}),
        &json!({"tools":["B","A"],"new":null}),
        &mut changes,
    );
    assert_eq!(changes.len(), 5);
    for path in ["1/model", "2/tools/0", "2/tools/1", "2/old", "2/new"] {
        assert!(
            changes
                .iter()
                .any(|line| line.starts_with(&format!("request {path}:")))
        );
    }
}

#[test]
fn claude_code_session_matches_every_messages_request_and_stream() {
    let fixture = fixture();
    let requests = fixture["requests"].as_array().unwrap();
    let streams = fixture["streams"].as_array().unwrap();
    assert_eq!(requests.len(), streams.len());
    let (server, client) = server_for("claude-sonnet-4-6");
    let responses: Vec<_> = streams
        .iter()
        .map(|s| events(s.as_array().unwrap()))
        .collect();
    let peer = thread::spawn(move || {
        let mut received = Vec::new();
        for stream in responses {
            let (request, body) = receive(&server);
            assert_eq!(request.method().as_str(), "POST");
            assert_eq!(request.url(), "/v1/messages");
            received.push(body);
            respond(
                request,
                200,
                &[("Content-Type", "text/event-stream")],
                stream,
            );
        }
        received
    });
    let options = RequestOptions {
        max_output_tokens: Some(32_000),
        ..options()
    };
    let mut history = vec![opening()];
    let (mut text, mut reasoning) = (Vec::new(), Vec::new());
    for turn in 0..requests.len() {
        let mut completed = None;
        for frame in client.request(&history, &options).unwrap() {
            match frame.unwrap() {
                Frame::Delta(delta) => match delta.channel {
                    OutputChannel::Text => text.push(delta.text),
                    OutputChannel::Reasoning => reasoning.push(delta.text),
                },
                Frame::Completed(reply) => assert!(completed.replace(reply).is_none()),
            }
        }
        let reply = completed.expect("a complete stream");
        assert_eq!(reply.replay["provider"], PROVIDER);
        if turn == 0 {
            let usage = reply.usage.as_deref().unwrap();
            assert_eq!(
                (usage.input_tokens, usage.output_tokens, usage.total_tokens),
                (Some(20), Some(8), Some(28))
            );
        }
        if turn + 1 == requests.len() {
            assert_eq!(reply.text, "Trial seven passed.");
            assert!(reply.calls.is_empty());
        } else {
            let results = trial_results(&reply);
            history.push(ModelItem::Assistant { reply, results });
        }
    }
    assert_eq!(reasoning.concat(), "Look up the trial.");
    assert_eq!(json!(text), fixture["text_deltas"]);
    let expected: Vec<_> = requests
        .iter()
        .map(|request| {
            let mut body = request["body"].clone();
            let [prompt] = body["system"].as_array().unwrap().as_slice() else {
                panic!("expected one system prompt")
            };
            body["system"] = json!([{
                "type":"text",
                "text":prompt.as_str().unwrap(),
                "cache_control":{"type":"ephemeral"}
            }]);
            with_cache_and_binding(body)
        })
        .collect();
    compare::requests(&expected, &peer.join().unwrap());
}

#[test]
fn developer_messages_after_the_start_are_reminders_after_tool_results() {
    let (reply, results) = first_turn();
    let history = [
        ModelItem::Developer("Be brief.".into()),
        opening(),
        ModelItem::Assistant { reply, results },
        ModelItem::Developer("The user is waiting.".into()),
        ModelItem::user("  "),
    ];
    let body = prepare(&history, &options()).unwrap();
    let system: Vec<&str> = body["system"]
        .as_array()
        .unwrap()
        .iter()
        .map(|block| block["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        system,
        ["Use the research tools for trial results.", "Be brief."]
    );
    let last = &body["messages"][2]["content"];
    assert_eq!(last[0]["type"], "tool_result");
    assert_eq!(
        last[1],
        json!({"type":"text","text":"<system-reminder>\nThe user is waiting.\n</system-reminder>"})
    );
    assert_eq!(last.as_array().unwrap().len(), 2);
}

#[test]
fn replies_without_native_evidence_carry_their_text_and_calls() {
    let written = ModelReply {
        id: "checkpoint:1".into(),
        text: "Summary so far.".into(),
        calls: vec![ToolCall {
            assignment: None,
            call_id: "host_call".into(),
            namespace: Some("research".into()),
            name: "read_trial".into(),
            input: ToolInput::Function {
                arguments: r#"{"trial":"trial-8"}"#.into(),
            },
        }],
        usage: None,
        replay: Value::Null,
    };
    let results = vec![ToolResult {
        call_id: "host_call".into(),
        output: ToolOutput::text(""),
    }];
    let history = [ModelItem::Assistant {
        reply: written,
        results,
    }];
    let body = prepare(&history, &options()).unwrap();
    assert_eq!(
        body["messages"],
        json!([
            {"role":"assistant","content":[
                {"type":"text","text":"Summary so far."},
                {"type":"tool_use","id":"host_call","name":"research__read_trial",
                    "input":{"trial":"trial-8"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"host_call"}]}
        ])
    );
}

#[test]
fn results_send_their_images_and_data_and_say_when_a_call_failed() {
    let call = |id: &str| ToolCall {
        assignment: None,
        call_id: id.into(),
        namespace: Some("research".into()),
        name: "read_trial".into(),
        input: ToolInput::Function {
            arguments: r#"{"trial":"trial-8"}"#.into(),
        },
    };
    let written = ModelReply {
        id: "written".into(),
        text: String::new(),
        calls: vec![call("shown"), call("failed"), call("silent")],
        usage: None,
        replay: Value::Null,
    };
    let shown = ToolOutput {
        preserve_parts: false,
        parts: vec![
            Part::Text {
                text: "Chart attached.".into(),
            },
            Part::Text { text: " \n".into() },
            Part::Image {
                media_type: "image/png".into(),
                data: "iVBORw0KGgo=".into(),
            },
            Part::Json {
                value: json!({"passed": true, "runs": 3}),
            },
        ],
        error: false,
    };
    let results = vec![
        ToolResult {
            call_id: "shown".into(),
            output: shown,
        },
        ToolResult {
            call_id: "failed".into(),
            output: ToolOutput::text("No such trial.").failed(),
        },
        ToolResult {
            call_id: "silent".into(),
            output: ToolOutput::default().failed(),
        },
    ];
    let history = [ModelItem::Assistant {
        reply: written,
        results,
    }];
    let body = prepare(&history, &options()).unwrap();
    assert_eq!(
        body["messages"][1]["content"],
        json!([
            {"type":"tool_result","tool_use_id":"shown","content":[
                {"type":"text","text":"Chart attached."},
                {"type":"image","source":{"type":"base64","media_type":"image/png",
                    "data":"iVBORw0KGgo="}},
                {"type":"text","text":r#"{"passed":true,"runs":3}"#}]},
            {"type":"tool_result","tool_use_id":"failed",
                "content":[{"type":"text","text":"No such trial."}],"is_error":true},
            {"type":"tool_result","tool_use_id":"silent","is_error":true}
        ])
    );
    // Namespaced results retain their block format under the profile, too.
    let profile = RequestOptions {
        context_management: true,
        presentation: presentation(),
        ..options()
    };
    let mut profiled = prepare(&history, &profile).unwrap();
    let marker = profiled["messages"][1]["content"][2]
        .as_object_mut()
        .unwrap()
        .remove("cache_control");
    assert_eq!(marker, Some(json!({"type":"ephemeral"})));
    assert_eq!(profiled["messages"][1], body["messages"][1]);
    for block in profiled["messages"][0]["content"].as_array().unwrap() {
        assert_eq!(block["name"], "mcp__research__read_trial");
    }
}

#[test]
fn replay_must_belong_to_this_key_model_and_reply() {
    let (reply, results) = first_turn();
    let replayed = |reply: ModelReply, model: &str, connection: &str| {
        let history = [
            opening(),
            ModelItem::Assistant {
                reply,
                results: results.clone(),
            },
        ];
        request_body(
            model,
            connection,
            &Settings::default(),
            &history,
            &options(),
        )
    };
    assert!(replayed(reply.clone(), MODEL, "fixture").is_ok());
    let other_key = replayed(reply.clone(), MODEL, "other").unwrap_err();
    assert_eq!(other_key.kind, ErrorKind::Auth);
    let other_model = replayed(reply.clone(), "claude-sonnet-5-5", "fixture").unwrap_err();
    assert_eq!(other_model.kind, ErrorKind::Invalid);
    let mut edited = reply.clone();
    edited.text = "Something else".into();
    assert_eq!(
        replayed(edited, MODEL, "fixture").unwrap_err().kind,
        ErrorKind::Invalid
    );
    let mut moved = reply;
    moved.calls[0].input = ToolInput::Function {
        arguments: r#"{"trial":"trial-9"}"#.into(),
    };
    assert_eq!(
        replayed(moved, MODEL, "fixture").unwrap_err().kind,
        ErrorKind::Invalid
    );
}

#[test]
fn only_a_user_message_or_tool_results_can_be_answered() {
    let (reply, _) = first_turn();
    let answered = ModelReply {
        calls: Vec::new(),
        ..reply
    };
    let error = prepare(&[], &options()).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    let ends_with_reply = [
        opening(),
        ModelItem::Assistant {
            reply: ModelReply {
                replay: Value::Null,
                text: "Done.".into(),
                ..answered
            },
            results: Vec::new(),
        },
    ];
    assert_eq!(
        prepare(&ends_with_reply, &options()).unwrap_err().kind,
        ErrorKind::Invalid
    );
}

#[test]
fn request_options_reach_the_wire() {
    let history = [opening()];
    let with = |change: &dyn Fn(&mut RequestOptions)| {
        let mut options = options();
        change(&mut options);
        prepare(&history, &options)
    };
    let none = with(&|options| options.tool_choice = ToolChoice::None).unwrap();
    assert_eq!(none["tool_choice"], json!({"type":"none"}));
    let required = with(&|options| options.tool_choice = ToolChoice::Required).unwrap();
    assert_eq!(required["tool_choice"], json!({"type":"any"}));
    let toolless = with(&|options| {
        options.tools.clear();
        options.tool_choice = ToolChoice::Required;
    });
    assert_eq!(toolless.unwrap_err().kind, ErrorKind::Invalid);
    let quiet = with(&|options| {
        options.tools.clear();
        options.tool_choice = ToolChoice::None;
    })
    .unwrap();
    assert!(quiet.get("tool_choice").is_none() && quiet.get("tools").is_none());
    let limited = with(&|options| options.max_output_tokens = Some(900)).unwrap();
    assert_eq!(limited["max_tokens"], 900);
    let schema = json!({"type":"object","properties":{"ok":{"type":"boolean"}},
        "required":["ok"],"additionalProperties":false});
    let shaped = with(&|options| {
        options.output_format = Some(OutputFormat::JsonSchema {
            name: "verdict".into(),
            description: None,
            schema: schema.clone(),
            strict: Some(true),
        });
    })
    .unwrap();
    assert_eq!(
        shaped["output_config"],
        json!({"effort":"medium","format":{"type":"json_schema","schema":schema}})
    );
    let any_object = with(&|options| options.output_format = Some(OutputFormat::JsonObject));
    assert_eq!(any_object.unwrap_err().kind, ErrorKind::Invalid);
    let custom = with(&|options| {
        options.tools[0].tools.push(Tool::Custom {
            name: "patch".into(),
            description: "Apply a patch".into(),
            format: None,
        });
    });
    assert_eq!(custom.unwrap_err().kind, ErrorKind::Invalid);
}

#[test]
fn limits_refusals_and_broken_streams_keep_evidence_and_usage() {
    let catalog = catalog("fixture");
    let start = json!({"type":"message_start","message":{"id":"msg_cut","type":"message",
        "role":"assistant","model":MODEL,"content":[],"stop_reason":null,
        "usage":{"input_tokens":8,"cache_read_input_tokens":3,"output_tokens":1}}});
    let call = [
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use",
            "id":"toolu_cut","name":"research__read_trial","input":{}}}),
        json!({"type":"content_block_delta","index":0,
            "delta":{"type":"input_json_delta","partial_json":"{}"}}),
        json!({"type":"content_block_stop","index":0}),
    ];
    let stopped = |reason: &str| {
        let mut events = vec![start.clone()];
        events.extend(call.iter().cloned());
        events.push(json!({"type":"message_delta","delta":{"stop_reason":reason,
            "stop_details":{"category":"cyber"}},"usage":{"output_tokens":5}}));
        events.push(json!({"type":"message_stop"}));
        read(&catalog, &events, |_| {}).unwrap_err()
    };
    for (reason, kind) in [
        ("max_tokens", ErrorKind::Truncated),
        ("model_context_window_exceeded", ErrorKind::Truncated),
        ("refusal", ErrorKind::Filtered),
        ("pause_turn", ErrorKind::Rejected),
        ("end_turn", ErrorKind::Invalid),
    ] {
        let error = stopped(reason);
        assert_eq!(error.kind, kind, "{reason}");
        let usage = error.usage.unwrap();
        assert_eq!(
            (
                usage.input_tokens,
                usage.cached_input_tokens,
                usage.output_tokens
            ),
            (Some(11), Some(3), Some(5))
        );
        assert_eq!(error.evidence["message"]["stop_reason"], reason);
        assert_eq!(error.evidence["provider"], PROVIDER);
    }
    assert!(stopped("refusal").message.contains("cyber"));

    // A limit reported before the stream broke off still names the limit.
    let mut events = vec![start.clone()];
    events.extend(call.iter().cloned());
    events.push(json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"}}));
    let cut = read(&catalog, &events, |_| {}).unwrap_err();
    assert_eq!(cut.kind, ErrorKind::Truncated);

    let mut events = vec![start.clone()];
    events.push(call[0].clone());
    events.push(json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}));
    let overloaded = read(&catalog, &events, |_| {}).unwrap_err();
    assert!(overloaded.is_transient());
    assert!(overloaded.message.contains("overloaded_error"));
    assert_eq!(
        overloaded.evidence["message"]["content"][0]["id"],
        "toolu_cut"
    );

    let broken = read(&catalog, &[start.clone(), call[1].clone()], |_| {}).unwrap_err();
    assert_eq!(broken.kind, ErrorKind::Invalid);
    let unknown = [
        start,
        json!({"type":"future_event"}),
        json!({"type":"ping"}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        json!({"type":"message_stop"}),
    ];
    assert_eq!(read(&catalog, &unknown, |_| {}).unwrap().text, "Hi");
}

#[test]
fn calls_to_tools_the_request_did_not_offer_keep_the_models_name() {
    let events = [
        json!({"type":"message_start","message":{"id":"msg_x","role":"assistant","content":[]}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use",
            "id":"toolu_x","name":"shell","input":{}}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
        json!({"type":"message_stop"}),
    ];
    let reply = read(&catalog("fixture"), &events, |_| {}).unwrap();
    assert_eq!(
        (
            reply.calls[0].namespace.as_deref(),
            reply.calls[0].name.as_str()
        ),
        (None, "shell")
    );
    assert_eq!(
        reply.calls[0].input,
        ToolInput::Function {
            arguments: "{}".into()
        }
    );
}

#[test]
fn keys_bind_replay_unless_the_host_names_an_identity() {
    let fixed = || Settings {
        connection: Some("host-conversations".into()),
        ..Settings::default()
    };
    let first = Claude::new("first-key", MODEL, fixed()).unwrap();
    let rotated = Claude::new("rotated-key", MODEL, fixed()).unwrap();
    assert_eq!(first.connection(), "host-conversations");
    assert_eq!(rotated.connection(), first.connection());
    let keyed = Claude::new("first-key", MODEL, Settings::default()).unwrap();
    assert_eq!(keyed.connection(), connection("first-key"));
    assert_ne!(connection("first-key"), connection("rotated-key"));
    let empty = Settings {
        connection: Some(" ".into()),
        ..Settings::default()
    };
    let refused = Claude::new("first-key", MODEL, empty).map(|_| ());
    assert_eq!(refused.unwrap_err().kind, ErrorKind::Invalid);
    let keyless = Claude::new(" ", MODEL, Settings::default()).map(|_| ());
    assert_eq!(keyless.unwrap_err().kind, ErrorKind::Auth);
    let clear = Settings {
        base_url: "http://api.anthropic.com/v1".into(),
        ..Settings::default()
    };
    let refused = Claude::new("key", MODEL, clear).map(|_| ());
    assert_eq!(refused.unwrap_err().kind, ErrorKind::Invalid);
}

// The loopback server below stands in for the Messages API.

fn server() -> (Server, Claude) {
    server_for(MODEL)
}

fn server_for(model: &str) -> (Server, Claude) {
    let server = Server::http("127.0.0.1:0").unwrap();
    let settings = Settings {
        base_url: format!("http://{}/v1", server.server_addr()),
        ..Settings::default()
    };
    let claude = Claude::new("fixture-key", model, settings).unwrap();
    (server, claude)
}

fn header<'a>(request: &'a Request, name: &'static str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|header| header.field.equiv(name))
        .map(|header| header.value.as_str())
}

fn receive(server: &Server) -> (Request, Value) {
    let mut request = server
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .expect("a request");
    let body = serde_json::from_reader(request.as_reader()).unwrap();
    (request, body)
}

fn respond(request: Request, status: u16, headers: &[(&str, &str)], body: String) {
    let mut response = tiny_http::Response::from_string(body).with_status_code(status);
    for (name, value) in headers {
        response = response.with_header(Header::from_bytes(*name, *value).unwrap());
    }
    request.respond(response).unwrap();
}

fn events(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

fn complete(claude: &Claude, history: &[ModelItem]) -> Result<ModelReply, ProviderError> {
    complete_with(claude, history, &options())
}

#[test]
fn thinking_only_end_turn_completes_and_replays_without_synthetic_text() {
    let (server, claude) = server();
    let stream = events(&[
        json!({"type":"message_start","message":{"id":"silent","role":"assistant","content":[]}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Thinking."}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"test-signature"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":90}}),
        json!({"type":"message_stop"}),
    ]);
    let worker = thread::spawn(move || {
        let (request, _) = receive(&server);
        respond(
            request,
            200,
            &[("Content-Type", "text/event-stream")],
            stream,
        );
    });
    let mut history = vec![ModelItem::user("Say nothing at all")];
    let reply = complete(&claude, &history).unwrap();
    worker.join().unwrap();
    assert!(reply.text.is_empty() && reply.calls.is_empty());
    assert_eq!(reply.usage.as_deref().unwrap().output_tokens, Some(90));
    let native = reply.replay["message"]["content"].clone();
    assert_eq!(native[0]["type"], "thinking");
    history.push(ModelItem::Assistant {
        reply,
        results: vec![],
    });
    history.push(ModelItem::user("Now say hello"));
    let request = prepare_for(&claude, &history);
    assert_eq!(request["messages"][1]["content"], native);
}

#[test]
fn requests_reach_the_messages_api_as_syzygy() {
    let (server, claude) = server();
    let fixture = fixture();
    let stream = events(fixture["streams"][0].as_array().unwrap());
    let worker = thread::spawn(move || {
        let (request, body) = receive(&server);
        assert_eq!(request.url(), "/v1/messages");
        assert_eq!(header(&request, "x-api-key"), Some("fixture-key"));
        assert_eq!(header(&request, "anthropic-version"), Some(VERSION));
        assert_eq!(header(&request, "anthropic-beta"), Some(BETAS));
        assert!(
            header(&request, "user-agent")
                .unwrap()
                .starts_with("Syzygy/")
        );
        assert_eq!(header(&request, "authorization"), None);
        assert_eq!(header(&request, "x-app"), None);
        assert_eq!(body["model"], MODEL);
        respond(
            request,
            200,
            &[("Content-Type", "text/event-stream")],
            stream,
        );
    });
    let history = [opening()];
    let reply = complete(&claude, &history).unwrap();
    assert_eq!(reply.calls[0].call_id, "toolu_fixture");
    assert_eq!(reply.replay["connection"], connection("fixture-key"));
    assert_eq!(
        claude.audit(&history, &options()).unwrap(),
        prepare_for(&claude, &history)
    );
    worker.join().unwrap();
}

fn prepare_for(claude: &Claude, history: &[ModelItem]) -> Value {
    request_body(
        MODEL,
        claude.connection(),
        &Settings::default(),
        history,
        &options(),
    )
    .unwrap()
}

// IMPORTANT PRODUCTION CODE - do not modify without explicitly asking the user
fn subscription_server_for(model: &str) -> (Server, Claude) {
    let server = Server::http("127.0.0.1:0").unwrap();
    let settings = Settings {
        base_url: format!("http://{}/v1", server.server_addr()),
        ..Settings::default()
    };
    let mut endpoint =
        syzygy_provider_http::endpoint(&settings.base_url, "messages", LABEL).unwrap();
    endpoint.set_query(Some("beta=true"));
    let files = syzygy_provider_http::endpoint(&settings.base_url, "files", LABEL).unwrap();
    let subscription = Arc::new(claude_subscription::Subscription::from_token(
        "fixture-token",
        "fixture-scope",
    ));
    let claude = Claude {
        endpoint,
        files,
        model: model.into(),
        connection: "fixture-scope".into(),
        settings,
        auth: Authentication::Subscription(subscription),
    };
    (server, claude)
}

#[test]
fn subscription_quota_is_a_separate_read_and_api_keys_skip_it() {
    let (_server, key_client) = server();
    assert!(key_client.account_usage().unwrap().is_empty());
    let (server, claude) = subscription_server_for(MODEL);
    let worker = thread::spawn(move || {
        let req = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .expect("account read");
        assert_eq!(req.method(), &tiny_http::Method::Get);
        assert_eq!(req.url(), "/api/oauth/usage");
        assert_eq!(header(&req, "authorization"), Some("Bearer fixture-token"));
        assert_eq!(header(&req, "x-api-key"), None);
        assert_eq!(req.body_length().unwrap_or(0), 0);
        req.respond(tiny_http::Response::from_string(
            r#"{"seven_day":{"utilization":42}}"#,
        ))
        .unwrap();
    });
    let metrics = claude.account_usage().unwrap();
    worker.join().unwrap();
    assert_eq!(
        metrics,
        [syzygy_runtime_contracts::model::AccountMetric::window("Weekly", 42., None).unwrap()]
    );
}

#[test]
fn subscription_requests_use_claude_codes_bearer_headers_and_endpoint() {
    let (server, claude) = subscription_server_for(MODEL);
    let stream = events(fixture()["streams"][0].as_array().unwrap());
    let worker = thread::spawn(move || {
        let (request, body) = receive(&server);
        assert_eq!(request.url(), "/v1/messages?beta=true");
        assert_eq!(
            header(&request, "authorization"),
            Some("Bearer fixture-token")
        );
        assert_eq!(header(&request, "x-api-key"), None);
        assert_eq!(header(&request, "anthropic-version"), Some("2023-06-01"));
        assert_eq!(
            header(&request, "anthropic-beta"),
            Some(claude_subscription::BETAS)
        );
        assert!(
            claude_subscription::BETAS
                .split(',')
                .any(|beta| beta == "per-turn-control-2026-07-01")
        );
        assert_eq!(header(&request, "x-app"), Some("cli"));
        assert!(
            header(&request, "user-agent")
                .unwrap()
                .starts_with("claude-cli/")
        );
        assert_eq!(
            body["system"][0]["text"],
            json!(claude_subscription::BILLING_HEADER)
        );
        assert!(body["system"][0].get("cache_control").is_none());
        assert_eq!(body["system"][1]["cache_control"]["type"], "ephemeral");
        respond(
            request,
            200,
            &[("Content-Type", "text/event-stream")],
            stream,
        );
    });
    let history = [opening()];
    let reply = complete(&claude, &history).unwrap();
    assert_eq!(reply.calls[0].call_id, "toolu_fixture");
    assert_eq!(claude.connection(), "fixture-scope");
    assert_eq!(
        claude.audit(&history, &options()).unwrap()["system"][0]["text"],
        json!(claude_subscription::BILLING_HEADER)
    );
    worker.join().unwrap();
}

#[test]
fn refusals_keep_anthropics_reason_and_retry_advice() {
    let (server, claude) = server();
    // Each refusal: its status, one header, and Anthropic's error type.
    let answers = [
        (529, ("retry-after", "7"), "overloaded_error"),
        (400, ("x-note", ""), "invalid_request_error"),
        (401, ("x-note", ""), "authentication_error"),
        (402, ("x-note", ""), "billing_error"),
        (500, ("x-should-retry", "false"), "api_error"),
        (409, ("x-should-retry", "true"), "conflict_error"),
        (404, ("request-id", "req_9"), "not_found_error"),
    ];
    let worker = thread::spawn(move || {
        for (status, header, kind) in answers {
            let body = json!({"type":"error","error":{"type":kind,"message":"Details"}});
            let (request, _) = receive(&server);
            respond(request, status, &[header], body.to_string());
        }
    });
    let history = [opening()];
    let failure = || complete(&claude, &history).unwrap_err();
    let overloaded = failure();
    assert_eq!(overloaded.retry_after(), Some(Duration::from_secs(7)));
    assert_eq!(overloaded.status, Some(529));
    assert!(overloaded.message.contains("overloaded_error"));
    assert_eq!(failure().kind, ErrorKind::Rejected);
    assert_eq!(failure().kind, ErrorKind::Auth);
    let billing = failure();
    assert_eq!((billing.kind, billing.status), (ErrorKind::Auth, Some(402)));
    let advised = failure();
    assert_eq!(
        (advised.kind, advised.status),
        (ErrorKind::Rejected, Some(500))
    );
    assert!(failure().is_transient());
    assert!(failure().message.ends_with("[request req_9]"));
    worker.join().unwrap();
}

#[test]
fn unreachable_servers_are_transient_and_unnamed_transport_text_stays_out() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = format!("http://{}/v1", listener.local_addr().unwrap());
    drop(listener);
    let settings = Settings {
        base_url: closed,
        connect_timeout: Duration::from_millis(200),
        ..Settings::default()
    };
    let claude = Claude::new("fixture-key", MODEL, settings).unwrap();
    let error = complete(&claude, &[opening()]).unwrap_err();
    assert!(error.is_transient() && error.disconnected);
    assert_eq!(error.message, "Anthropic is unreachable");
}

#[test]
fn a_stream_that_stops_early_is_transient_with_what_arrived() {
    let (server, claude) = server();
    let start = json!({"type":"message_start","message":{"id":"msg_short","role":"assistant",
        "content":[],"usage":{"input_tokens":4,"output_tokens":1}}});
    let text = [
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Par"}}),
    ];
    let mut body = events(&[start]);
    body.push_str(&events(&text));
    let worker = thread::spawn(move || {
        let (request, _) = receive(&server);
        respond(request, 200, &[("Content-Type", "text/event-stream")], body);
        let (request, _) = receive(&server);
        respond(
            request,
            200,
            &[("Content-Type", "application/json")],
            "{}".into(),
        );
    });
    let history = [opening()];
    let mut frames = claude.request(&history, &options()).unwrap();
    let delta = frames.next().unwrap().unwrap();
    assert_eq!(
        delta,
        Frame::Delta(OutputDelta {
            channel: OutputChannel::Text,
            text: "Par".into()
        })
    );
    let error = frames.next().unwrap().unwrap_err();
    assert!(error.is_transient());
    assert_eq!(error.evidence["message"]["content"][0]["text"], "Par");
    assert_eq!(error.usage.unwrap().input_tokens, Some(4));
    assert!(frames.next().is_none());
    // A second request while the first is still held opens its own
    // connection: the first one's runtime is not running.
    let error = claude.request(&history, &options()).err().unwrap();
    assert_eq!(error.kind, ErrorKind::Invalid);
    worker.join().unwrap();
}

#[test]
fn replay_scopes_name_this_adapter() {
    let scope = ReplayScope {
        provider: PROVIDER,
        model: MODEL,
        connection: "fixture",
    };
    let (reply, _) = first_turn();
    assert!(scope.open(&reply.replay).is_ok());
}

/// Files a test host keeps, and the uploads providers record.
#[derive(Default)]
struct Kept {
    bytes: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
    uploads: std::sync::Mutex<std::collections::HashMap<(String, String), Uploaded>>,
}

impl Kept {
    fn keep(&self, media_type: &str, name: Option<&str>, bytes: &[u8]) -> FileRef {
        let sha256 = format!("{:x}", Sha256::digest(bytes));
        self.bytes
            .lock()
            .unwrap()
            .insert(sha256.clone(), bytes.to_vec());
        FileRef {
            sha256,
            media_type: media_type.into(),
            size: bytes.len() as u64,
            name: name.map(str::to_owned),
        }
    }
}

impl FileReader for Kept {
    fn read(&self, file: &FileRef) -> Result<Vec<u8>, ProviderError> {
        self.bytes
            .lock()
            .unwrap()
            .get(&file.sha256)
            .cloned()
            .ok_or_else(|| ProviderError::invalid("no such file"))
    }

    fn uploaded(&self, account: &str, file: &FileRef) -> Option<Uploaded> {
        let key = (account.to_owned(), file.sha256.clone());
        self.uploads.lock().unwrap().get(&key).cloned()
    }

    fn record_upload(&self, account: &str, file: &FileRef, upload: &Uploaded) {
        let key = (account.to_owned(), file.sha256.clone());
        self.uploads.lock().unwrap().insert(key, upload.clone());
    }
}

const REPORT: &[u8] = b"%PDF-1.7 the quarterly report";

#[test]
fn user_parts_go_as_text_image_and_document_blocks() {
    let kept = Arc::new(Kept::default());
    let notes = kept.keep("text/markdown", Some("notes.md"), b"# Notes\nRuns: 3");
    let sheet = kept.keep("application/vnd.ms-excel", Some("runs.xls"), b"xls");
    let gone = FileRef {
        sha256: "0".repeat(64),
        media_type: "application/pdf".into(),
        size: 3,
        name: Some("old.pdf".into()),
    };
    let encoded = |bytes: &[u8]| {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(bytes)
    };
    let parts = vec![
        Part::Text {
            text: "Compare these.".into(),
        },
        Part::Image {
            media_type: "image/png".into(),
            data: "iVBORw0KGgo=".into(),
        },
        Part::Document {
            media_type: "application/pdf".into(),
            data: encoded(REPORT),
            name: Some("report.pdf".into()),
        },
        Part::File(notes),
        Part::File(sheet),
        Part::File(gone),
    ];
    let mut options = options();
    options.files = Some(Files::new(kept));
    let sources = wire::Sources {
        files: options.files.as_ref(),
        connection: "fixture",
        until: 0,
        audit: false,
    };
    let (_, body) = wire::prepare(
        MODEL,
        Settings::default().format(MODEL, false),
        &[ModelItem::User(parts)],
        &options,
        &sources,
    )
    .unwrap();
    assert_eq!(
        body["messages"][0]["content"],
        json!([
            {"type":"text","text":"Compare these."},
            {"type":"image","source":{"type":"base64","media_type":"image/png",
                "data":"iVBORw0KGgo="}},
            {"type":"document","source":{"type":"base64","media_type":"application/pdf",
                "data":encoded(REPORT)},"title":"report.pdf"},
            {"type":"document","source":{"type":"text","media_type":"text/plain",
                "data":"# Notes\nRuns: 3"},"title":"notes.md"},
            {"type":"text","text":"[application/vnd.ms-excel file \"runs.xls\" not shown]"},
            {"type":"text","text":"[application/pdf file \"old.pdf\" is no longer available]"},
        ])
    );
}

fn complete_with(
    claude: &Claude,
    history: &[ModelItem],
    options: &RequestOptions,
) -> Result<ModelReply, ProviderError> {
    for frame in claude.request(history, options)? {
        if let Frame::Completed(reply) = frame? {
            return Ok(reply);
        }
    }
    Err(ProviderError::transient("the stream ended without a reply"))
}

fn raw(server: &Server) -> (Request, String) {
    let mut request = server
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .expect("a request");
    let mut body = String::new();
    request.as_reader().read_to_string(&mut body).unwrap();
    (request, body)
}

#[test]
fn a_stored_file_is_uploaded_once_and_sent_by_its_id() {
    let (server, claude) = server();
    let kept = Arc::new(Kept::default());
    let report = kept.keep("application/pdf", Some("report.pdf"), REPORT);
    let mut options = options();
    options.files = Some(Files::new(kept.clone()));
    let history = [ModelItem::User(vec![
        Part::Text {
            text: "Summarize it.".into(),
        },
        Part::File(report.clone()),
    ])];
    let audited = claude.audit(&history, &options).unwrap();
    assert_eq!(
        audited["messages"][0]["content"][1],
        json!({"type":"document","source":{"type":"stored_file","sha256":report.sha256},
            "title":"report.pdf"}),
        "an audit names a file not uploaded yet by its digest, never its bytes"
    );

    let fixture = fixture();
    let stream = events(fixture["streams"][0].as_array().unwrap());
    let worker = thread::spawn(move || {
        let (upload, form) = raw(&server);
        assert_eq!(upload.url(), "/v1/files");
        assert_eq!(header(&upload, "x-api-key"), Some("fixture-key"));
        assert_eq!(header(&upload, "anthropic-version"), Some(VERSION));
        assert_eq!(header(&upload, "anthropic-beta"), None);
        assert!(
            header(&upload, "content-type")
                .unwrap()
                .starts_with("multipart/form-data")
        );
        assert!(form.contains("filename=\"report.pdf\""));
        assert!(form.contains("Content-Type: application/pdf"));
        assert!(form.contains("%PDF-1.7 the quarterly report"));
        assert!(form.contains("name=\"expires_in_seconds\"\r\n\r\n604800"));
        respond(
            upload,
            200,
            &[("Content-Type", "application/json")],
            json!({"id":"file_report","type":"file"}).to_string(),
        );
        for _ in 0..2 {
            let (request, body) = receive(&server);
            assert_eq!(request.url(), "/v1/messages");
            assert_eq!(
                body["messages"][0]["content"][1],
                json!({"type":"document","source":{"type":"file","file_id":"file_report"},
                    "title":"report.pdf"})
            );
            respond(
                request,
                200,
                &[("Content-Type", "text/event-stream")],
                stream.clone(),
            );
        }
    });
    complete_with(&claude, &history, &options).unwrap();
    // The upload is remembered: the next request sends no file again.
    complete_with(&claude, &history, &options).unwrap();
    worker.join().unwrap();
    let upload = kept.uploaded(claude.connection(), &report).unwrap();
    assert_eq!(upload.id, "file_report");
    assert_eq!(
        claude.audit(&history, &options).unwrap()["messages"][0]["content"][1]["source"],
        json!({"type":"file","file_id":"file_report"})
    );
}

#[test]
fn a_file_that_cannot_be_uploaded_goes_inline() {
    let (server, claude) = server();
    let kept = Arc::new(Kept::default());
    let chart = kept.keep("image/png", None, b"png bytes");
    let mut options = options();
    options.files = Some(Files::new(kept.clone()));
    let history = [ModelItem::User(vec![
        Part::Text {
            text: "Describe it.".into(),
        },
        Part::File(chart.clone()),
    ])];
    let fixture = fixture();
    let stream = events(fixture["streams"][0].as_array().unwrap());
    let worker = thread::spawn(move || {
        let (upload, _) = raw(&server);
        assert_eq!(upload.url(), "/v1/files");
        respond(upload, 403, &[], json!({"type":"error"}).to_string());
        let (request, body) = receive(&server);
        assert_eq!(request.url(), "/v1/messages");
        assert_eq!(
            body["messages"][0]["content"][1],
            json!({"type":"image","source":{"type":"base64","media_type":"image/png",
                "data":"cG5nIGJ5dGVz"}})
        );
        respond(
            request,
            200,
            &[("Content-Type", "text/event-stream")],
            stream,
        );
    });
    complete_with(&claude, &history, &options).unwrap();
    worker.join().unwrap();
    assert!(kept.uploaded(claude.connection(), &chart).is_none());
}

/// Top-level tools go by their own names, as Claude Code's do, and their
/// calls come back with no namespace.
#[test]
fn top_level_tools_keep_their_own_names() {
    let native = RequestOptions {
        tools: vec![ToolNamespace {
            name: String::new(),
            description: String::new(),
            tools: vec![Tool::Function(FunctionTool {
                name: "Read".into(),
                description: "Read a file.".into(),
                parameters: json!({"type":"object","properties":{"file_path":{"type":"string"}}}),
                strict: false,
            })],
        }],
        ..RequestOptions::default()
    };
    let history = [ModelItem::user("Read a.txt")];
    let body = prepare(&history, &native).unwrap();
    assert_eq!(body["tools"][0]["name"], "Read");
    let sources = wire::Sources {
        files: None,
        connection: "fixture",
        until: 0,
        audit: true,
    };
    let catalog = wire::prepare(
        MODEL,
        Settings::default().format(MODEL, false),
        &history,
        &native,
        &sources,
    )
    .unwrap()
    .0;
    let events = [
        json!({"type":"message_start","message":{"id":"msg_x","role":"assistant","content":[]}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use",
            "id":"toolu_x","name":"Read","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta",
            "partial_json":"{\"file_path\":\"a.txt\"}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
        json!({"type":"message_stop"}),
    ];
    let reply = read(&catalog, &events, |_| {}).unwrap();
    assert_eq!(
        (
            reply.calls[0].namespace.as_deref(),
            reply.calls[0].name.as_str()
        ),
        (None, "Read")
    );
    let history = [
        opening(),
        ModelItem::Assistant {
            reply,
            results: vec![ToolResult {
                call_id: "toolu_x".into(),
                output: ToolOutput::text("hello"),
            }],
        },
    ];
    let plain = prepare(&history, &native).unwrap();
    let profile = RequestOptions {
        context_management: true,
        presentation: presentation(),
        ..native
    };
    let profiled = prepare(&history, &profile).unwrap();
    let content = "/messages/2/content/0/content";
    assert_eq!(
        plain.pointer(content).unwrap(),
        &json!([{"type":"text","text":"hello"}])
    );
    assert_eq!(profiled.pointer(content).unwrap(), "hello");
}

/// Another model's free-form call replays as the one string a free-form
/// tool takes when it is offered as a function.
#[test]
fn another_models_free_form_call_replays_as_its_input() {
    let patch = "*** Begin Patch\n*** End Patch";
    let reply = ModelReply {
        id: "resp_1".into(),
        text: String::new(),
        calls: vec![ToolCall {
            assignment: None,
            call_id: "call_1".into(),
            namespace: None,
            name: "apply_patch".into(),
            input: ToolInput::Custom {
                input: patch.into(),
            },
        }],
        usage: None,
        replay: Value::Null,
    };
    let results = vec![ToolResult {
        call_id: "call_1".into(),
        output: ToolOutput::text("Done!"),
    }];
    let history = [
        ModelItem::user("Patch it."),
        ModelItem::Assistant { reply, results },
    ];
    let body = prepare(&history, &RequestOptions::default()).unwrap();
    assert_eq!(
        body["messages"][1]["content"][0],
        json!({"type":"tool_use","id":"call_1","name":"apply_patch","input":{"input":patch}})
    );
}

#[test]
fn context_edits_are_authorized_on_the_actual_http_request() {
    let (server, claude) = server();
    let stream = events(fixture()["streams"][0].as_array().unwrap());
    let worker = thread::spawn(move || {
        let (request, body) = receive(&server);
        assert!(body["context_management"]["edits"].is_array());
        assert!(
            header(&request, "anthropic-beta")
                .unwrap()
                .split(',')
                .any(|b| b.trim() == "context-management-2025-06-27")
        );
        respond(
            request,
            200,
            &[("Content-Type", "text/event-stream")],
            stream,
        );
    });
    let mut request = options();
    request.context_management = true;
    request.presentation = presentation();
    let frames = claude.request(&[opening()], &request).unwrap();
    assert!(
        frames
            .into_iter()
            .any(|f| matches!(f.unwrap(), Frame::Completed(_)))
    );
    worker.join().unwrap();
}

#[test]
fn hosted_abilities_and_profile_context_are_explicit_wire_settings() {
    use syzygy_runtime_contracts::model::ProviderTool;
    let options = RequestOptions {
        context_management: true,
        presentation: presentation(),
        provider_model: None,
        typed_tools: Default::default(),
        provider_tools: vec![
            ProviderTool::WebSearch {
                allowed_domains: vec!["example.org".into()],
                blocked_domains: vec![],
            },
            ProviderTool::WebFetch,
            ProviderTool::CodeExecution,
        ],
        ..Default::default()
    };
    let body = prepare(&[opening()], &options).unwrap();
    assert_eq!(
        body["context_management"]["edits"][0],
        json!({"type":"clear_thinking_20251015","keep":"all"})
    );
    assert_eq!(body["tools"][0]["allowed_domains"], json!(["example.org"]));
    assert_eq!(body["tools"][1]["name"], "web_fetch");
    assert_eq!(body["tools"][2]["name"], "code_execution");
    assert!(
        prepare(&[opening()], &RequestOptions::default())
            .unwrap()
            .get("context_management")
            .is_none()
    );
}

#[test]
fn search_domain_exclusions_are_enforced_by_the_provider() {
    use syzygy_runtime_contracts::model::ProviderTool;
    let mut options = RequestOptions::default();
    options.provider_tools.push(ProviderTool::WebSearch {
        allowed_domains: vec![],
        blocked_domains: vec!["blocked.invalid".into()],
    });
    let tools = &prepare(&[opening()], &options).unwrap()["tools"];
    assert_eq!(tools[0]["blocked_domains"], json!(["blocked.invalid"]));
    assert!(tools[0].get("allowed_domains").is_none());
}

#[test]
fn native_bash_has_a_local_handler_but_uses_the_provider_schema() {
    let mut native = RequestOptions {
        tools: vec![ToolNamespace {
            name: String::new(),
            description: String::new(),
            tools: vec![Tool::Function(FunctionTool {
                name: "bash".into(),
                description: "local".into(),
                parameters: json!({"type":"object"}),
                strict: false,
            })],
        }],
        typed_tools: [("bash".into(), "bash_20250124".into())].into(),
        ..Default::default()
    };
    let history = [ModelItem::user("Read a.txt")];
    assert_eq!(
        prepare(&history, &native).unwrap()["tools"],
        json!([{"name":"bash","type":"bash_20250124"}])
    );
    native.tools.clear();
    assert!(prepare(&history, &native).is_err());
}

#[test]
fn profile_defaults_yield_to_explicit_effort_and_output_limit() {
    let mut profile = RequestOptions {
        context_management: true,
        presentation: presentation(),
        ..Default::default()
    };
    let defaults = prepare(&[opening()], &profile).unwrap();
    assert_eq!(defaults["output_config"]["effort"], "medium");
    assert_eq!(defaults["max_tokens"], 128_000);
    profile.reasoning_effort = Some("high".into());
    profile.max_output_tokens = Some(4096);
    let explicit = prepare(&[opening()], &profile).unwrap();
    assert_eq!(explicit["output_config"]["effort"], "high");
    assert_eq!(explicit["max_tokens"], 4096);
}

#[test]
fn an_effort_change_is_a_message_after_what_was_sent() {
    let (reply, results) = first_turn();
    let sent = [opening(), ModelItem::Assistant { reply, results }];
    let before = prepare(&sent, &options()).unwrap();
    let mut history = sent.to_vec();
    history.extend([
        ModelItem::Reasoning("low".into()),
        ModelItem::Reasoning("high".into()),
    ]);
    // Tool results still wait for an answer, whatever the effort.
    let changed = prepare(&history, &options()).unwrap();
    history.push(ModelItem::user("Go on."));
    let after = prepare(&history, &options()).unwrap();
    let update = json!({"role":"system","content":[],"output_config":{"effort":"high"}});
    for body in [&changed, &after] {
        assert_eq!(body["output_config"], before["output_config"]);
        assert_eq!(body["messages"][3], update);
        assert_eq!(body["messages"][0], before["messages"][0]);
        assert_eq!(body["messages"][1], before["messages"][1]);
    }
    assert_eq!(changed["messages"].as_array().unwrap().len(), 4);
    assert_eq!(after["messages"][4]["role"], "user");
}

#[test]
fn fast_requests_ask_for_the_faster_speed() {
    let mut options = options();
    let standard = prepare(&[opening()], &options).unwrap();
    assert!(standard.get("speed").is_none());
    options.fast = true;
    assert_eq!(prepare(&[opening()], &options).unwrap()["speed"], "fast");
    let settings = Settings::default();
    let model = "claude-sonnet-5-6";
    let refused = request_body(model, "fixture", &settings, &[opening()], &options);
    assert_eq!(refused.unwrap_err().kind, ErrorKind::Invalid);
}

#[test]
fn server_search_continues_a_paused_reply_with_the_original_blocks() {
    let (server, claude) = server();
    let worker = thread::spawn(move || {
        for (id, reason, text) in [
            ("first", "pause_turn", "part one"),
            ("second", "end_turn", "part two"),
        ] {
            let (request, body) = receive(&server);
            if id == "second" {
                let previous = body["messages"].as_array().unwrap().last().unwrap();
                assert_eq!(previous["role"], "assistant");
                assert_eq!(previous["content"][0]["text"], "part one");
            }
            let s = events(&[
                json!({"type":"message_start","message":{"id":id,"model":MODEL,"type":"message","role":"assistant","content":[],"usage":{"input_tokens":10}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":2}}),
                json!({"type":"message_stop"}),
            ]);
            respond(request, 200, &[("Content-Type", "text/event-stream")], s);
        }
    });
    let mut opts = options();
    opts.provider_tools = vec![syzygy_runtime_contracts::model::ProviderTool::WebSearch {
        allowed_domains: vec![],
        blocked_domains: vec![],
    }];
    let reply = complete_with(&claude, &[opening()], &opts).unwrap();
    assert_eq!(reply.text, "part onepart two");
    assert_eq!(reply.usage.unwrap().output_tokens, Some(4));
    worker.join().unwrap();
}
