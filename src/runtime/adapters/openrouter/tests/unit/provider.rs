use super::*;
use serde_json::{Value, json};
use std::{net::TcpListener, thread};
use syzygy_runtime_contracts::model::{
    ErrorKind, FunctionTool, ModelReply, OutputFormat, Part, ReplayScope, Tool, ToolCall,
    ToolChoice, ToolInput, ToolNamespace, ToolOutput, ToolResult,
};
use tiny_http::{Header, Request, Response, Server};

fn tools() -> Vec<ToolNamespace> {
    vec![ToolNamespace {
        name: "workspace".into(),
        description: "Workspace".into(),
        tools: vec![Tool::Function(FunctionTool {
            name: "read".into(),
            description: "Read text".into(),
            parameters: json!({"type":"object"}),
            strict: false,
        })],
    }]
}

/// What the agent under test asks of every request.
fn options() -> RequestOptions {
    RequestOptions {
        instructions: Some("Use workspace tools".into()),
        tools: tools(),
        reasoning_effort: Some("medium".into()),
        ..RequestOptions::default()
    }
}

fn settings(server: &Server) -> Settings {
    Settings {
        base_url: format!("http://{}/api/v1", server.server_addr()),
        ..Settings::default()
    }
}

fn provider(server: &Server) -> ChatCompletions {
    ChatCompletions::new("fixture-key", "provider/model", settings(server)).unwrap()
}

#[test]
fn account_read_keeps_key_limits_when_credit_balance_is_denied() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let client = provider(&server);
    let worker = thread::spawn(move || client.account_usage());
    for (path, status, body) in [
        ("/api/v1/key", 200, r#"{"data":{"limit_remaining":0}}"#),
        ("/api/v1/credits", 403, "not authorized"),
    ] {
        let req = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .expect("account GET");
        assert_eq!(req.method(), &tiny_http::Method::Get);
        assert_eq!(req.url(), path);
        assert_eq!(req.body_length().unwrap_or(0), 0);
        assert_eq!(header(&req, "authorization"), Some("Bearer fixture-key"));
        req.respond(Response::from_string(body).with_status_code(status))
            .unwrap();
    }
    assert_eq!(
        worker.join().unwrap().unwrap(),
        [syzygy_runtime_contracts::model::AccountMetric::Amount {
            label: "Key budget left".into(),
            value: 0.,
            unit: "USD".into()
        }]
    );
}

/// A loopback address where nothing listens.
fn closed_port() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}/api/v1", listener.local_addr().unwrap())
}

/// Drain one response to the agent's request into its reply and the text it streamed.
fn complete(
    provider: &ChatCompletions,
    history: &[ModelItem],
) -> Result<(ModelReply, String), ProviderError> {
    let mut text = String::new();
    for frame in provider.request(history, &options())? {
        match frame? {
            Frame::Delta(delta) => text.push_str(&delta.text),
            Frame::Completed(reply) => return Ok((reply, text)),
        }
    }
    Err(ProviderError::transient("stream ended without a reply"))
}

fn header<'a>(request: &'a Request, name: &'static str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|header| header.field.equiv(name))
        .map(|header| header.value.as_str())
}

fn request(server: &Server) -> (Request, Value) {
    let mut request = server
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .expect("mock request");
    assert_eq!(request.url(), "/api/v1/chat/completions");
    assert_eq!(
        header(&request, "authorization"),
        Some("Bearer fixture-key")
    );
    assert_eq!(header(&request, "content-type"), Some("application/json"));
    let data = serde_json::from_reader(request.as_reader()).unwrap();
    (request, data)
}

fn send(request: Request, chunks: &[Value], done: bool) {
    let mut body = String::from(": heartbeat\n\n");
    for chunk in chunks {
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    if done {
        body.push_str("data: [DONE]\n\n");
    }
    request
        .respond(
            Response::from_string(body)
                .with_header(Header::from_bytes("Content-Type", "text/event-stream").unwrap()),
        )
        .unwrap();
}

/// A settled reply sealed for `model` and the fixture key, as OpenRouter's
/// own replies are.
fn sealed(model: &str, id: &str, native: Value, calls: Vec<ToolCall>) -> ModelReply {
    let Value::Object(mut fields) = native else {
        panic!("native fields must be an object");
    };
    fields.insert("id".into(), id.into());
    let scope = ReplayScope {
        provider: "openrouter",
        model,
        connection: &connection("fixture-key"),
    };
    ModelReply {
        id: id.into(),
        text: String::new(),
        usage: None,
        calls,
        replay: scope.seal(fields),
    }
}

fn body(
    model: &str,
    settings: &Settings,
    history: &[ModelItem],
    options: &RequestOptions,
) -> Value {
    let body = request_body(
        model,
        &connection("fixture-key"),
        settings,
        history,
        options,
    );
    serde_json::from_str(&body.unwrap()).unwrap()
}

#[test]
fn streaming_replays_namespaced_calls_results_and_reasoning_across_requests() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let provider = provider(&server);
    let worker = thread::spawn(move || {
        let (first, body) = request(&server);
        assert_eq!(header(&first, "http-referer"), None);
        assert_eq!(body["model"], "provider/model");
        assert_eq!(body["reasoning"]["effort"], "medium");
        assert_eq!(body["provider"], json!({"require_parameters":true}));
        assert_eq!(
            body["messages"][0],
            json!({"role":"system","content":"Use workspace tools"})
        );
        assert_eq!(
            body["messages"][1],
            json!({"role":"user","content":"Read a file"})
        );
        assert_eq!(
            body["tools"][0],
            json!({"type":"function","function":{"name":"workspace__read",
                "description":"Read text","parameters":{"type":"object"}}})
        );
        let block = json!({"type":"reasoning.encrypted","data":"opaque","format":"test"});
        send(
            first,
            &[
                json!({"id":"r1","model":"provider/model-0601","provider":"Fixture","choices":[{"index":0,"delta":{"reasoning_details":[block],"tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"workspace__","arguments":"{\"path\":"}}]}}]}),
                json!({"id":"r1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"read","arguments":"\"src/lib.rs\"}"}}]},"finish_reason":"tool_calls"}]}),
            ],
            true,
        );
        let (second, body) = request(&server);
        assert_eq!(body["messages"][2]["reasoning_details"], json!([block]));
        assert_eq!(
            body["messages"][2]["tool_calls"],
            json!([{"id":"c","type":"function","function":{"name":"workspace__read","arguments":"{\"path\":\"src/lib.rs\"}"}}])
        );
        assert_eq!(
            body["messages"][3],
            json!({"role":"tool","tool_call_id":"c","content":"contents"})
        );
        send(
            second,
            &[
                json!({"id":"r2","choices":[{"index":0,"delta":{"content":"Read "}}]}),
                json!({"id":"r2","choices":[{"index":0,"delta":{"content":"it."},"finish_reason":"stop"}],"usage":{"completion_tokens":2,"cost":0.00001234}}),
            ],
            true,
        );
    });
    let mut history = vec![ModelItem::user("Read a file")];
    let (first, _) = complete(&provider, &history).unwrap();
    assert_eq!(first.calls[0].namespace.as_deref(), Some("workspace"));
    assert_eq!(first.calls[0].name, "read");
    assert!(!first.replay.to_string().contains("fixture-key"));
    assert_eq!(first.replay["served_model"], "provider/model-0601");
    assert_eq!(first.replay["upstream_provider"], "Fixture");
    assert_eq!(first.replay["finish_reason"], "tool_calls");
    history.push(ModelItem::Assistant {
        reply: first,
        results: vec![ToolResult {
            call_id: "c".into(),
            output: ToolOutput::text("contents"),
        }],
    });
    let (reply, text) = complete(&provider, &history).unwrap();
    assert_eq!(reply.text, "Read it.");
    assert_eq!(text, reply.text);
    assert_eq!(reply.replay["usage"]["completion_tokens"], 2);
    assert_eq!(reply.usage.as_ref().unwrap().cost_usd_nanos, Some(12340));
    assert_eq!(reply.usage.unwrap().output_tokens, Some(2));
    worker.join().unwrap();

    let options = options();
    let defaults = Settings::default();
    let audit = |key: &str, model: &str, history: &[ModelItem], options: &RequestOptions| {
        request_body(model, &connection(key), &defaults, history, options)
    };
    assert!(
        audit(
            "different-account-key",
            "provider/model",
            &history,
            &options
        )
        .is_err()
    );
    assert!(audit("fixture-key", "provider/model", &history, &options).is_ok());
    // Replaying a settled call does not depend on the tools a request offers.
    let without_tools = audit(
        "fixture-key",
        "provider/model",
        &history,
        &RequestOptions::default(),
    );
    let without_tools: Value = serde_json::from_str(&without_tools.unwrap()).unwrap();
    assert_eq!(
        without_tools["messages"][1]["tool_calls"][0]["function"]["name"],
        "workspace__read"
    );
    assert!(without_tools.get("tools").is_none());
    let mut unbound = history.clone();
    if let ModelItem::Assistant { reply, .. } = &mut unbound[1] {
        reply.replay.as_object_mut().unwrap().remove("connection");
    }
    assert!(audit("fixture-key", "provider/model", &unbound, &options).is_err());
    assert!(audit("fixture-key", "different", &history, &options).is_err());
}

#[test]
fn a_clean_stop_cannot_replace_a_required_result() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let provider = provider(&server);
    let requests = [
        RequestOptions {
            summarizing: true,
            ..options()
        },
        RequestOptions {
            tool_choice: ToolChoice::Required,
            ..options()
        },
        RequestOptions {
            output_format: Some(OutputFormat::JsonObject),
            ..options()
        },
    ];
    let count = requests.len();
    let worker = thread::spawn(move || {
        for _ in 0..count {
            let (request, _) = request(&server);
            send(
                request,
                &[
                    json!({"id":"silent","choices":[{"index":0,"delta":{"content":""},"finish_reason":"stop"}]}),
                ],
                true,
            );
        }
    });
    for options in requests {
        let frames = provider
            .request(&[ModelItem::user("Answer")], &options)
            .unwrap();
        assert_eq!(frames.last().unwrap().unwrap_err().kind, ErrorKind::Empty);
    }
    worker.join().unwrap();
}

#[test]
fn incomplete_replies_are_retryable_and_unknown_tools_reach_the_host() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let provider = provider(&server);
    let call = |name: &str, reason: &str| {
        json!({"id":"r","choices":[{"index":0,"delta":{"tool_calls":[{
            "index":0,"id":"c","type":"function","function":{"name":name,"arguments":"{}"}
        }]},"finish_reason":reason}]})
    };
    let text = |id: &str, text: &str, reason: &str| json!({"id":id,"choices":[{"index":0,"delta":{"content":text},"finish_reason":reason}]});
    let responses = [
        (vec![call("workspace__read", "tool_calls")], false),
        (vec![call("workspace__read", "length")], true),
        (vec![text("r", "", "tool_calls")], true),
        (vec![text("r", "Withheld", "content_filter")], true),
        (vec![text("r", " ", "stop")], true),
        (vec![call("unsupported", "tool_calls")], true),
        (
            vec![
                json!({"id":"one","choices":[{"index":0,"delta":{"content":"partial"}}]}),
                text("two", " other response", "stop"),
            ],
            true,
        ),
    ];
    let worker = thread::spawn(move || {
        for (chunks, done) in responses {
            let (request, _) = request(&server);
            send(request, &chunks, done);
        }
    });
    let history = [ModelItem::user("Hi")];
    let mut outcomes = (0..7).map(|_| complete(&provider, &history));
    let mut failure = || outcomes.next().unwrap().unwrap_err().kind;
    assert!(matches!(failure(), ErrorKind::Transient { .. })); // no [DONE]
    assert_eq!(failure(), ErrorKind::Truncated);
    assert_eq!(failure(), ErrorKind::Invalid); // promised tool calls are missing
    assert_eq!(failure(), ErrorKind::Filtered);
    let (silent, _) = outcomes.next().unwrap().unwrap();
    assert_eq!(silent.text, " ");
    assert!(silent.calls.is_empty());
    let (unknown, _) = outcomes.next().unwrap().unwrap();
    assert_eq!(unknown.calls[0].namespace, None);
    assert_eq!(unknown.calls[0].name, "unsupported");
    assert_eq!(
        outcomes.next().unwrap().unwrap_err().kind,
        ErrorKind::Invalid
    );
    worker.join().unwrap();
}

#[test]
fn refused_requests_report_their_status_and_requested_delay() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let attributed = Settings {
        referer: Some("https://fca.example".into()),
        title: Some("FCA".into()),
        ..settings(&server)
    };
    let provider = ChatCompletions::new("fixture-key", "provider/model", attributed).unwrap();
    let worker = thread::spawn(move || {
        for (status, delay) in [(429, Some("1.5")), (401, None), (400, None)] {
            let (request, _) = request(&server);
            assert_eq!(
                header(&request, "http-referer"),
                Some("https://fca.example")
            );
            assert_eq!(header(&request, "x-title"), Some("FCA"));
            let mut response = Response::from_string(
                r#"{"usage":{"prompt_tokens":2},"error":{"message":"private details"}}"#,
            )
            .with_status_code(status);
            if let Some(delay) = delay {
                response.add_header(Header::from_bytes("Retry-After", delay).unwrap());
            }
            request.respond(response).unwrap();
        }
    });
    let history = [ModelItem::user("Hi")];
    let errors: Vec<_> = (0..3)
        .map(|_| provider.request(&history, &options()).err().unwrap())
        .collect();
    assert_eq!(
        errors[0].kind,
        ErrorKind::Transient {
            retry_after: Some(Duration::from_millis(1500))
        }
    );
    assert_eq!(errors[0].status, Some(429));
    assert_eq!(errors[0].usage.as_ref().unwrap().input_tokens, Some(2));
    assert_eq!(*errors[0].evidence, json!({"usage":{"prompt_tokens":2}}));
    assert_eq!(errors[1].kind, ErrorKind::Auth);
    assert_eq!(errors[2].kind, ErrorKind::Rejected);
    worker.join().unwrap();
}

#[test]
fn request_bodies_carry_each_requests_options() {
    let routed = Settings {
        upstream: Some("deepinfra".into()),
        tool_names: ToolNames::Flat,
        ..Settings::default()
    };
    let mut strict = tools();
    if let Tool::Function(read) = &mut strict[0].tools[0] {
        read.strict = true;
    }
    let options = RequestOptions {
        context_management: false,
        presentation: Default::default(),
        summarizing: false,
        provider_model: None,
        typed_tools: Default::default(),
        provider_tools: vec![],
        instructions: Some("Route the request.".into()),
        tools: strict,
        tool_choice: ToolChoice::Required,
        max_output_tokens: Some(256),
        output_format: Some(OutputFormat::JsonSchema {
            name: "route".into(),
            description: None,
            schema: json!({"type":"object"}),
            strict: Some(true),
        }),
        reasoning_effort: Some("high".into()),
        fast: false,
        cancellation: None,
        files: None,
    };
    let history = [ModelItem::user("Hi")];
    let sent = body("provider/model", &routed, &history, &options);
    let expected = json!({
        "model": "provider/model",
        "messages": [
            {"role": "system", "content": "Route the request."},
            {"role": "user", "content": "Hi"}
        ],
        "stream": true,
        "max_tokens": 256,
        "tool_choice": "required",
        "tools": [{"type": "function", "function": {
            "name": "read", "description": "Read text",
            "parameters": {"type": "object"}, "strict": true
        }}],
        "response_format": {"type": "json_schema", "json_schema": {
            "name": "route", "schema": {"type": "object"}, "strict": true
        }},
        "reasoning": {"effort": "high"},
        "provider": {"only": ["deepinfra"], "allow_fallbacks": false, "require_parameters": true}
    });
    assert_eq!(sent.to_string(), expected.to_string());

    let quiet = RequestOptions {
        tool_choice: ToolChoice::None,
        output_format: Some(OutputFormat::JsonObject),
        ..RequestOptions::default()
    };
    let sent = body("provider/model", &Settings::default(), &history, &quiet);
    assert_eq!(sent["tool_choice"], "none");
    assert_eq!(sent["response_format"], json!({"type":"json_object"}));
    assert!(sent.get("provider").is_none() && sent.get("max_tokens").is_none());

    // Flat names must not collide across namespaces.
    let mut twice = tools();
    twice.push(ToolNamespace {
        name: "notes".into(),
        ..tools().remove(0)
    });
    let collision = RequestOptions {
        tools: twice,
        ..RequestOptions::default()
    };
    let clash = request_body("provider/model", "c", &routed, &history, &collision);
    assert_eq!(clash.unwrap_err().kind, ErrorKind::Invalid);
    assert!(
        request_body(
            "provider/model",
            "c",
            &Settings::default(),
            &history,
            &collision
        )
        .is_ok()
    );
}

#[test]
fn a_call_to_an_unoffered_tool_replays_under_the_name_the_model_used() {
    let call = ToolCall {
        assignment: None,
        call_id: "c".into(),
        namespace: None,
        name: "unsupported".into(),
        input: ToolInput::Function {
            arguments: "{}".into(),
        },
    };
    let history = [
        ModelItem::user("Hi"),
        ModelItem::Assistant {
            reply: sealed("provider/model", "r1", json!({}), vec![call]),
            results: vec![ToolResult {
                call_id: "c".into(),
                output: ToolOutput::text("no such tool"),
            }],
        },
    ];
    let sent = body("provider/model", &Settings::default(), &history, &options());
    assert_eq!(
        sent["messages"][2]["tool_calls"][0]["function"]["name"],
        "unsupported"
    );
    assert_eq!(sent["messages"][3]["content"], "no such tool");
}

#[test]
fn tool_messages_carry_a_result_as_text_and_its_media_follows() {
    let call = ToolCall {
        assignment: None,
        call_id: "c".into(),
        namespace: Some("workspace".into()),
        name: "read".into(),
        input: ToolInput::Function {
            arguments: "{}".into(),
        },
    };
    let output = ToolOutput {
        preserve_parts: false,
        parts: vec![
            Part::Text {
                text: "Unreadable.".into(),
            },
            Part::Json {
                value: json!({"path": "chart.png"}),
            },
            Part::Image {
                media_type: "image/png".into(),
                data: "iVBORw0KGgo=".into(),
            },
        ],
        error: true,
    };
    let history = [
        ModelItem::user("Hi"),
        ModelItem::Assistant {
            reply: sealed("provider/model", "r1", json!({}), vec![call]),
            results: vec![ToolResult {
                call_id: "c".into(),
                output,
            }],
        },
    ];
    let sent = body("provider/model", &Settings::default(), &history, &options());
    assert_eq!(
        sent["messages"][3],
        json!({"role":"tool","tool_call_id":"c",
            "content":"Unreadable.\n{\"path\":\"chart.png\"}\n[attached below]"})
    );
    assert_eq!(
        sent["messages"][4],
        json!({"role":"user","content":[
            {"type":"text","text":"Attached by the result of call c:"},
            {"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgo="}},
        ]}),
        "a tool message takes no images, so they follow the tool messages"
    );
    assert_eq!(sent["messages"].as_array().unwrap().len(), 5);
}

#[test]
fn user_content_carries_images_pdfs_and_text_documents() {
    let history = [ModelItem::User(vec![
        Part::Text {
            text: "Compare.".into(),
        },
        Part::Image {
            media_type: "image/webp".into(),
            data: "UklGRg==".into(),
        },
        Part::Document {
            media_type: "application/pdf".into(),
            data: "JVBERi0xLjc=".into(),
            name: Some("report.pdf".into()),
        },
        Part::Document {
            media_type: "text/csv".into(),
            data: "YSxiCjEsMg==".into(),
            name: Some("runs.csv".into()),
        },
        Part::Document {
            media_type: "application/zip".into(),
            data: "UEsDBA==".into(),
            name: None,
        },
    ])];
    let sent = body("provider/model", &Settings::default(), &history, &options());
    assert_eq!(
        sent["messages"][1],
        json!({"role":"user","content":[
            {"type":"text","text":"Compare."},
            {"type":"image_url","image_url":{"url":"data:image/webp;base64,UklGRg=="}},
            {"type":"file","file":{"filename":"report.pdf",
                "file_data":"data:application/pdf;base64,JVBERi0xLjc="}},
            {"type":"text","text":"File \"runs.csv\":\na,b\n1,2"},
            {"type":"text","text":"[application/zip file not shown]"},
        ]})
    );
    let text = [ModelItem::user("Just text.")];
    let sent = body("provider/model", &Settings::default(), &text, &options());
    assert_eq!(
        sent["messages"][1]["content"], "Just text.",
        "text alone stays a string"
    );
}

#[test]
fn deepseek_requests_get_its_schema_and_reasoning_changes() {
    let model = "deepseek/deepseek-v4.1-flash";
    let mut tools = tools();
    if let Tool::Function(read) = &mut tools[0].tools[0] {
        read.parameters =
            json!({"type":"object","properties":{"path":{"type":"string","pattern":"\\S"}}});
    }
    let options = RequestOptions {
        tools,
        ..RequestOptions::default()
    };
    let history = [
        ModelItem::user("First"),
        ModelItem::Assistant {
            reply: sealed(model, "r1", json!({"reasoning":null}), Vec::new()),
            results: Vec::new(),
        },
        ModelItem::Assistant {
            reply: sealed(
                model,
                "r2",
                json!({"reasoning":"Thought it through."}),
                Vec::new(),
            ),
            results: Vec::new(),
        },
        ModelItem::user("Next"),
    ];
    let sent = body(model, &Settings::default(), &history, &options);
    let pattern = &sent["tools"][0]["function"]["parameters"]["properties"]["path"]["pattern"];
    assert_eq!(pattern, "^[\\s\\S]*\\S[\\s\\S]*$");
    assert_eq!(sent["messages"][1]["reasoning_content"], "");
    assert!(sent["messages"][1].get("reasoning").is_none());
    assert_eq!(sent["messages"][2]["reasoning"], "Thought it through.");
    assert!(sent["messages"][2].get("reasoning_content").is_none());

    let generic = body(
        "provider/model",
        &Settings::default(),
        &[ModelItem::user("Hi")],
        &options,
    );
    assert_eq!(
        generic["tools"][0]["function"]["parameters"]["properties"]["path"]["pattern"],
        "\\S"
    );
}

#[test]
fn requests_outside_its_capabilities_are_refused_before_sending() {
    let settings = Settings {
        base_url: closed_port(),
        ..Settings::default()
    };
    let provider = ChatCompletions::new("fixture-key", "provider/model", settings).unwrap();
    assert!(!provider.support().freeform_tools);
    let custom = RequestOptions {
        tools: vec![ToolNamespace {
            name: "workspace".into(),
            description: "Workspace".into(),
            tools: vec![Tool::Custom {
                name: "patch".into(),
                description: "Apply a patch".into(),
                format: None,
            }],
        }],
        ..RequestOptions::default()
    };
    let history = [ModelItem::user("Hi")];
    let Err(error) = provider.request(&history, &custom) else {
        panic!("OpenRouter accepted a custom tool");
    };
    // A request that was sent would have failed as unreachable instead.
    assert_eq!(error.kind, ErrorKind::Invalid);
}

#[test]
fn transport_failures_are_transient_and_keep_transport_text_out() {
    // Hold the address without listening so another parallel fixture cannot claim it.
    let reserved =
        socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    reserved
        .bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into())
        .unwrap();
    let unreachable = Settings {
        base_url: format!(
            "http://{}/api/v1",
            reserved.local_addr().unwrap().as_socket().unwrap()
        ),
        connect_timeout: Duration::from_millis(200),
        ..Settings::default()
    };
    let provider = ChatCompletions::new("fixture-key", "provider/model", unreachable).unwrap();
    let history = [ModelItem::user("Hi")];
    let error = provider.request(&history, &options()).err().unwrap();
    assert!(error.is_transient() && error.disconnected);
    assert_eq!(error.message, "OpenRouter is unreachable");

    // A connection that opens and then fails may have delivered the request.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        drop(listener.accept().unwrap());
        listener
    });
    let closing = Settings {
        base_url: format!("http://{address}/api/v1"),
        ..Settings::default()
    };
    let provider = ChatCompletions::new("fixture-key", "provider/model", closing).unwrap();
    let error = provider.request(&history, &options()).err().unwrap();
    assert!(error.is_transient() && error.disconnected);
    assert_ne!(error.message, "OpenRouter is unreachable");
    let listener = server.join().unwrap();
    listener.set_nonblocking(true).unwrap();
    let again = listener.accept().map(|_| ()).unwrap_err().kind();
    assert_eq!(again, std::io::ErrorKind::WouldBlock);
}

#[test]
fn base_urls_must_keep_the_key_off_the_network_in_clear_text() {
    let open = |base_url: &str| {
        let settings = Settings {
            base_url: base_url.into(),
            ..Settings::default()
        };
        ChatCompletions::new("fixture-key", "provider/model", settings).map(|_| ())
    };
    for accepted in [
        "https://openrouter.ai/api/v1/",
        "http://127.0.0.1:8080/api/v1",
        "http://localhost:8080",
        "http://[::1]:8080/v1",
    ] {
        assert!(open(accepted).is_ok(), "{accepted}");
    }
    for refused in [
        "http://openrouter.ai/api/v1",
        "ftp://127.0.0.1/",
        "not a url",
    ] {
        assert_eq!(
            open(refused).unwrap_err().kind,
            ErrorKind::Invalid,
            "{refused}"
        );
    }
}

#[test]
fn unusable_replies_keep_evidence_and_usage_without_offering_calls() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let provider = provider(&server);
    let worker = thread::spawn(move || {
        let replies = [
            json!({"id":"cut","usage":{"completion_tokens":9},"choices":[{"index":0,"delta":{
                "reasoning":"Thinking","tool_calls":[{"index":0,"id":"c","type":"function",
                "function":{"name":"workspace__read","arguments":"{\"pa"}}]},"finish_reason":"length"}]}),
            json!({"id":"blank","usage":{"completion_tokens":0},"choices":[{"index":0,"delta":{"content":" "},"finish_reason":"stop"}]}),
            json!({"id":"held","usage":{"prompt_tokens":3,"completion_tokens":2},
                "choices":[{"index":0,"delta":{"content":"No.","tool_calls":[{"index":0,"id":"c",
                    "function":{"name":"workspace__read","arguments":"{}"}}]},"finish_reason":"content_filter"}]}),
            json!({"id":"partial","usage":{"prompt_tokens":12},"choices":[{"index":0,
                "delta":{"tool_calls":[{"index":-1}]},"finish_reason":"length"}]}),
        ];
        for reply in replies {
            let (request, _) = request(&server);
            send(request, &[reply], true);
        }
        let (request, _) = request(&server);
        send(
            request,
            &[json!({"id":"lost","usage":{"completion_tokens":42}})],
            false,
        );
    });
    let history = [ModelItem::user("Hi")];
    let failure = || complete(&provider, &history).unwrap_err();
    let cut = failure();
    assert_eq!(cut.kind, ErrorKind::Truncated);
    assert_eq!(cut.evidence["finish_reason"], "length");
    assert_eq!(cut.evidence["usage"]["completion_tokens"], 9);
    assert_eq!(cut.usage.unwrap().output_tokens, Some(9));
    let (blank, _) = complete(&provider, &history).unwrap();
    assert!(blank.text.trim().is_empty() && blank.calls.is_empty());
    assert_eq!(blank.replay["finish_reason"], "stop");
    assert_eq!(blank.usage.unwrap().output_tokens, Some(0));
    let held = failure();
    assert_eq!(held.kind, ErrorKind::Filtered);
    assert_eq!(held.evidence["finish_reason"], "content_filter");
    assert_eq!(held.usage.unwrap().total_tokens, Some(5));
    let partial = failure();
    assert_eq!(partial.kind, ErrorKind::Truncated);
    assert_eq!(partial.usage.unwrap().input_tokens, Some(12));
    let lost = failure();
    assert!(lost.is_transient());
    assert_eq!(lost.usage.unwrap().output_tokens, Some(42));
    worker.join().unwrap();
}

#[test]
fn a_fixed_replay_identity_survives_a_key_change() {
    let fixed = || Settings {
        connection: Some("host-conversations".into()),
        ..Settings::default()
    };
    let first = ChatCompletions::new("first-key", "provider/model", fixed()).unwrap();
    let rotated = ChatCompletions::new("rotated-key", "provider/model", fixed()).unwrap();
    assert_eq!(first.connection(), "host-conversations");
    assert_eq!(rotated.connection(), first.connection());
    let keyed = ChatCompletions::new("first-key", "provider/model", Settings::default()).unwrap();
    assert_eq!(keyed.connection(), connection("first-key"));
    let empty = Settings {
        connection: Some(" ".into()),
        ..Settings::default()
    };
    let refused = ChatCompletions::new("first-key", "provider/model", empty).map(|_| ());
    assert_eq!(refused.unwrap_err().kind, ErrorKind::Invalid);
}

#[test]
fn account_discovery_uses_user_preferences_and_records_model_support() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let client = provider(&server);
    let worker = thread::spawn(move || {
        let req = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(req.url(), "/api/v1/models/user");
        assert_eq!(header(&req, "authorization"), Some("Bearer fixture-key"));
        req.respond(Response::from_string(json!({"data":[{"id":"test","architecture":{"input_modalities":["text","image"]},"context_length":512,"supported_parameters":["tools","reasoning"],"top_provider":{"max_completion_tokens":64}},{"id":"chat-only","supported_parameters":[]}]}).to_string())).unwrap();
    });
    let list = client.models().unwrap();
    worker.join().unwrap();
    assert_eq!(list[0].id, "test");
    assert_eq!(list.len(), 1, "a model without tools is left out");
    assert_eq!(
        list[0].support.media,
        [syzygy_runtime_contracts::model::MediaKind::Image]
    );
    assert_eq!(
        list[0].support.reasoning,
        ["minimal", "low", "medium", "high", "xhigh", "max"]
    );
    assert_eq!((list[0].context_window, list[0].output_limit), (512, 64));
}
#[test]
fn only_one_reasoning_effort_fits_a_chat_completion() {
    let settings = Settings::deepseek();
    let history = [
        ModelItem::user("hello"),
        ModelItem::Reasoning("max".into()),
        ModelItem::user("again"),
    ];
    let body = request_body("deepseek-flash", "key", &settings, &history, &options());
    assert_eq!(body.unwrap_err().kind, ErrorKind::Invalid);
}
#[test]
fn deepseek_uses_the_chat_codec_without_router_options() {
    let settings = Settings {
        dialect: Dialect::DeepSeek,
        base_url: closed_port(),
        ..Default::default()
    };
    let provider = ChatCompletions::new("fixture-key", "deepseek-flash", settings.clone()).unwrap();
    let history = [ModelItem::user("hello")];
    let mut options = options();
    assert!(
        request_body(
            "deepseek-flash",
            provider.connection(),
            &settings,
            &history,
            &options
        )
        .is_err()
    );
    options.reasoning_effort = Some("high".into());
    let body: Value = serde_json::from_str(
        &request_body(
            "deepseek-flash",
            provider.connection(),
            &settings,
            &history,
            &options,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        provider.wire(),
        syzygy_runtime_contracts::model::WireKind::ChatCompletions(
            syzygy_runtime_contracts::model::Dialect::DeepSeek
        )
    );
    assert_eq!(body["reasoning_effort"], "high");
    assert!(body.get("provider").is_none() && body.get("reasoning").is_none());
    assert_eq!(body["tools"][0]["type"], "function");
}

#[test]
fn a_reply_may_take_longer_than_the_wait_for_each_part() {
    use std::io::{Read as _, Write as _};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/api/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.read(&mut [0; 65_536]).unwrap();
        let head =
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
        stream.write_all(head.as_bytes()).unwrap();
        for n in 0..8 {
            let choice = json!({"index": 0, "delta": {"content": n.to_string()}});
            let part = json!({"id": "r", "choices": [choice]});
            write!(stream, "data: {part}\n\n").unwrap();
            thread::sleep(Duration::from_millis(250));
        }
        let choice = json!({"index": 0, "delta": {}, "finish_reason": "stop"});
        let end = json!({"id": "r", "choices": [choice]});
        write!(stream, "data: {end}\n\ndata: [DONE]\n\n").unwrap();
    });
    let settings = Settings {
        base_url,
        timeout: Duration::from_secs(1),
        ..Settings::default()
    };
    let provider = ChatCompletions::new("fixture-key", "provider/model", settings).unwrap();
    let (_, text) = complete(&provider, &[ModelItem::user("go")]).unwrap();
    assert_eq!(text, "01234567");
    server.join().unwrap();
}
