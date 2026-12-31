use std::{
    fs,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use serde_json::{Value, json};
use syzygy_runtime_contracts::model::{
    ErrorKind, Frame, ModelItem, ProviderError, RequestOptions, Transport, WireKind,
};
use tempfile::tempdir;
use tiny_http::{Header, Request, Server};

use super::*;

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
    let mut text = String::new();
    request.as_reader().read_to_string(&mut text).unwrap();
    let body = if text.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap()
    };
    (request, body)
}

fn reply(request: Request, status: u16, body: String, content_type: &str) {
    request
        .respond(
            tiny_http::Response::from_string(body)
                .with_status_code(status)
                .with_header(Header::from_bytes("Content-Type", content_type).unwrap()),
        )
        .unwrap();
}

fn reply_json(request: Request, status: u16, value: Value) {
    reply(request, status, value.to_string(), "application/json");
}

fn reply_sse(request: Request, body: String) {
    reply(request, 200, body, "text/event-stream");
}

fn endpoints(server: &Server) -> Endpoints {
    let address = server.server_addr();
    Endpoints {
        device_code: format!("http://{address}/login/device/code"),
        access_token: format!("http://{address}/login/oauth/access_token"),
        user: format!("http://{address}/user"),
        api: format!("http://{address}"),
    }
}

fn options() -> RequestOptions {
    RequestOptions {
        instructions: Some("Work carefully.".into()),
        ..RequestOptions::default()
    }
}

fn model_row(id: &str, endpoints: &[&str]) -> Value {
    json!({
        "id": id,
        "name": format!("{id} name"),
        "version": id,
        "model_picker_enabled": true,
        "supported_endpoints": endpoints,
        "capabilities": {
            "family": "fixture",
            "limits": {
                "max_context_window_tokens": 200000,
                "max_prompt_tokens": 180000,
                "max_output_tokens": 32000,
                "vision": {
                    "max_prompt_image_size": 5242880,
                    "max_prompt_images": 4,
                    "supported_media_types": ["image/png", "application/pdf"]
                }
            },
            "supports": {
                "adaptive_thinking": true,
                "reasoning_effort": ["low", "medium", "high"],
                "streaming": true,
                "structured_outputs": true,
                "tool_calls": true,
                "vision": true
            }
        }
    })
}

#[test]
fn device_flow_stores_a_private_grant_and_sign_out_removes_only_it() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let dir = tempdir().unwrap();
    let store = Store::with_endpoints(dir.path().join("syzygy"), endpoints(&server)).unwrap();
    let worker = thread::spawn(move || {
        let (request, body) = receive(&server);
        assert_eq!(request.url(), "/login/device/code");
        assert!(
            header(&request, "user-agent")
                .unwrap()
                .starts_with("Syzygy/")
        );
        assert_eq!(
            body,
            json!({"client_id": "Ov23li8tweQw6odWQebz", "scope": "read:user"})
        );
        reply_json(
            request,
            200,
            json!({
                "device_code": "device-1",
                "user_code": "ABCD-1234",
                "verification_uri": "https://github.com/login/device",
                "expires_in": 900,
                "interval": 0
            }),
        );
        let (request, body) = receive(&server);
        assert_eq!(request.url(), "/login/oauth/access_token");
        assert_eq!(body["client_id"], "Ov23li8tweQw6odWQebz");
        assert_eq!(body["device_code"], "device-1");
        assert_eq!(
            body["grant_type"],
            "urn:ietf:params:oauth:grant-type:device_code"
        );
        reply_json(request, 200, json!({"error": "authorization_pending"}));
        let (request, body) = receive(&server);
        assert_eq!(request.url(), "/login/oauth/access_token");
        assert_eq!(body["device_code"], "device-1");
        reply_json(
            request,
            200,
            json!({"access_token": "gho_fixture", "token_type": "bearer"}),
        );
        let (request, _) = receive(&server);
        assert_eq!(request.url(), "/user");
        assert_eq!(
            header(&request, "authorization"),
            Some("Bearer gho_fixture")
        );
        assert_eq!(header(&request, "x-github-api-version"), None);
        reply_json(request, 200, json!({"id": 42, "login": "FixtureUser"}));
    });
    let shown = Arc::new(Mutex::new(None));
    let slot = shown.clone();
    let scope = store
        .sign_in(|login| {
            *slot.lock().unwrap() = Some(login.clone());
            Ok(())
        })
        .unwrap();
    worker.join().unwrap();
    let login = shown.lock().unwrap().clone().unwrap();
    assert_eq!(login.verification_uri, "https://github.com/login/device");
    assert_eq!(login.user_code, "ABCD-1234");
    assert_eq!(scope, account::account_scope("42", "FixtureUser"));
    assert_eq!(store.scope().unwrap(), scope);

    let grant = store.directory().join("copilot.grant");
    assert!(grant.exists());
    #[cfg(windows)]
    assert!(!String::from_utf8_lossy(&fs::read(&grant).unwrap()).contains("gho_fixture"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&grant).unwrap().permissions().mode() & 0o077,
            0
        );
    }
    let sentinel = store.directory().join("other.grant");
    fs::write(&sentinel, b"keep").unwrap();
    store.sign_out().unwrap();
    assert!(!grant.exists());
    assert_eq!(fs::read(&sentinel).unwrap(), b"keep");
    store.sign_out().unwrap();
    assert_eq!(store.scope().unwrap_err().kind, ErrorKind::Auth);
}

#[test]
fn models_map_supported_endpoints_and_capabilities() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let dir = tempdir().unwrap();
    let store = Store::with_endpoints(dir.path(), endpoints(&server)).unwrap();
    store.store_grant("fixture-token", "FixtureUser").unwrap();
    let worker = thread::spawn(move || {
        let (request, _) = receive(&server);
        assert_eq!(request.url(), "/models");
        assert_eq!(
            header(&request, "authorization"),
            Some("Bearer fixture-token")
        );
        assert_eq!(header(&request, "x-github-api-version"), Some("2026-06-01"));
        assert!(
            header(&request, "user-agent")
                .unwrap()
                .starts_with("Syzygy/")
        );
        let mut disabled = model_row("claude-disabled", &["/v1/messages"]);
        disabled["policy"] = json!({"state": "disabled"});
        let mut no_tools = model_row("gpt-no-tools", &["/chat/completions"]);
        no_tools["capabilities"]["supports"]["tool_calls"] = json!(false);
        reply_json(
            request,
            200,
            json!({
                "data": [
                    model_row("claude-fixture", &["/v1/messages"]),
                    model_row("gpt-fixture", &["/responses", "/chat/completions"]),
                    model_row("gemini-fixture", &["/chat/completions"]),
                    disabled,
                    no_tools,
                    "not a model",
                    {"id": "no-endpoints", "model_picker_enabled": true,
                     "capabilities": {"limits": {"max_prompt_tokens": 10, "max_output_tokens": 10},
                     "supports": {"tool_calls": true}}}
                ]
            }),
        );
    });
    let models = store.models().unwrap();
    worker.join().unwrap();
    let ids: Vec<&str> = models.iter().map(|m| m.served.id.as_str()).collect();
    assert_eq!(ids, ["claude-fixture", "gpt-fixture", "gemini-fixture"]);
    assert_eq!(models[0].wire, WireKind::AnthropicMessages);
    assert_eq!(models[1].wire, WireKind::OpenAiResponses);
    assert_eq!(models[2].wire, WireKind::ChatCompletions(Dialect::Plain));
    assert_eq!(models[0].served.context_window, 200_000);
    assert_eq!(models[0].served.output_limit, 32_000);
    assert_eq!(
        models[0].served.default_reasoning.as_deref(),
        Some("medium")
    );
    assert_eq!(
        models[0].served.support.reasoning,
        ["low", "medium", "high"]
    );
    assert!(models[0].served.support.json_output);
    assert_eq!(
        models[0].served.support.media,
        [
            syzygy_runtime_contracts::model::MediaKind::Image,
            syzygy_runtime_contracts::model::MediaKind::Document
        ]
    );
    assert!(
        crate::cached_model("claude-fixture").is_some(),
        "listed models are available to registration"
    );
}

#[test]
fn refused_model_lookup_reports_the_gateway_error() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let dir = tempdir().unwrap();
    let store = Store::with_endpoints(dir.path(), endpoints(&server)).unwrap();
    store.store_grant("fixture-token", "FixtureUser").unwrap();
    let worker = thread::spawn(move || {
        let (request, _) = receive(&server);
        reply_json(request, 401, json!({"message": "Bad credentials"}));
    });
    let error = store.models().unwrap_err();
    worker.join().unwrap();
    assert_eq!(error.kind, ErrorKind::Auth);
    assert_eq!(error.status, Some(401));
    assert!(error.message.contains("Bad credentials"));
}

fn complete(transport: &Copilot, history: &[ModelItem]) -> Result<Vec<Frame>, ProviderError> {
    transport.request(history, &options())?.collect()
}

#[test]
fn chat_wire_sends_copilot_headers_and_reads_streamed_text() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let dir = tempdir().unwrap();
    let store = Store::with_endpoints(dir.path(), endpoints(&server)).unwrap();
    store.store_grant("fixture-token", "FixtureUser").unwrap();
    let worker = thread::spawn(move || {
        let (request, _) = receive(&server);
        assert_eq!(request.url(), "/models");
        reply_json(
            request,
            200,
            json!({"data": [model_row("copilot-chat-fixture", &["/chat/completions"])]}),
        );
        let (request, body) = receive(&server);
        assert_eq!(request.url(), "/chat/completions");
        assert_eq!(
            header(&request, "authorization"),
            Some("Bearer fixture-token")
        );
        assert_eq!(header(&request, "x-github-api-version"), Some("2026-06-01"));
        assert_eq!(
            header(&request, "openai-intent"),
            Some("conversation-edits")
        );
        assert_eq!(header(&request, "x-initiator"), Some("user"));
        assert_eq!(header(&request, "x-interaction-id"), Some("chat-1"));
        assert_eq!(header(&request, "copilot-vision-request"), None);
        assert!(
            header(&request, "user-agent")
                .unwrap()
                .starts_with("Syzygy/")
        );
        assert_eq!(body["model"], "copilot-chat-fixture");
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["content"], "Hi");
        reply_sse(
            request,
            format!(
                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                json!({"id":"r1","choices":[{"index":0,"delta":{"content":"O"},"finish_reason":null}]}),
                json!({"id":"r1","choices":[{"index":0,"delta":{"content":"K"},"finish_reason":"stop"}]})
            ),
        );
    });
    let transport = store
        .transport("copilot-chat-fixture", Some("chat-1"))
        .unwrap();
    let frames = complete(&transport, &[ModelItem::user("Hi")]).unwrap();
    worker.join().unwrap();
    let text: String = frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::Delta(delta) => Some(delta.text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "OK");
    let reply = frames
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Completed(reply) => Some(reply),
            _ => None,
        })
        .unwrap();
    assert_eq!(reply.text, "OK");
}

#[test]
fn messages_wire_sends_anthropic_beta_and_billing_free_request() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let dir = tempdir().unwrap();
    let store = Store::with_endpoints(dir.path(), endpoints(&server)).unwrap();
    store.store_grant("fixture-token", "FixtureUser").unwrap();
    let worker = thread::spawn(move || {
        let (request, _) = receive(&server);
        assert_eq!(request.url(), "/models");
        reply_json(
            request,
            200,
            json!({"data": [model_row("copilot-claude-fixture", &["/v1/messages"])]}),
        );
        let (request, body) = receive(&server);
        assert_eq!(request.url(), "/v1/messages");
        assert_eq!(
            header(&request, "authorization"),
            Some("Bearer fixture-token")
        );
        assert_eq!(header(&request, "x-github-api-version"), Some("2026-06-01"));
        assert_eq!(header(&request, "anthropic-version"), Some("2023-06-01"));
        assert_eq!(
            header(&request, "anthropic-beta"),
            Some("interleaved-thinking-2025-05-14")
        );
        assert_eq!(
            header(&request, "openai-intent"),
            Some("conversation-edits")
        );
        assert_eq!(header(&request, "x-initiator"), Some("user"));
        assert_eq!(body["model"], "copilot-claude-fixture");
        assert!(
            !body["system"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("x-anthropic-billing-header")
        );
        let events = [
            json!({"type":"message_start","message":{"id":"m1","role":"assistant","content":[],"usage":{"input_tokens":2,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"OK"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
            json!({"type":"message_stop"}),
        ];
        let stream: String = events
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect();
        reply_sse(request, stream);
    });
    let transport = store
        .transport("copilot-claude-fixture", Some("chat-2"))
        .unwrap();
    let frames = complete(&transport, &[ModelItem::user("Hi")]).unwrap();
    worker.join().unwrap();
    let reply = frames
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Completed(reply) => Some(reply),
            _ => None,
        })
        .unwrap();
    assert_eq!(reply.text, "OK");
}

#[test]
fn responses_wire_sends_copilot_headers_and_reads_completed_items() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let dir = tempdir().unwrap();
    let store = Store::with_endpoints(dir.path(), endpoints(&server)).unwrap();
    store.store_grant("fixture-token", "FixtureUser").unwrap();
    let worker = thread::spawn(move || {
        let (request, _) = receive(&server);
        assert_eq!(request.url(), "/models");
        reply_json(
            request,
            200,
            json!({"data": [model_row("copilot-response-fixture", &["/responses"])]}),
        );
        let (request, body) = receive(&server);
        assert_eq!(request.url(), "/responses");
        assert_eq!(
            header(&request, "authorization"),
            Some("Bearer fixture-token")
        );
        assert_eq!(header(&request, "x-github-api-version"), Some("2026-06-01"));
        assert_eq!(
            header(&request, "openai-intent"),
            Some("conversation-edits")
        );
        assert_eq!(header(&request, "x-initiator"), Some("user"));
        assert_eq!(body["model"], "copilot-response-fixture");
        assert_eq!(body["input"][0]["role"], "developer");
        assert_eq!(body["input"][1]["role"], "user");
        let event = json!({
            "type": "response.completed",
            "response": {
                "id": "resp_1",
                "status": "completed",
                "output": [{
                    "type": "message",
                    "id": "msg_1",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "OK"}]
                }],
                "usage": {"input_tokens": 2, "output_tokens": 1}
            }
        });
        reply_sse(
            request,
            format!("event: response.completed\ndata: {event}\n\n"),
        );
    });
    let transport = store
        .transport("copilot-response-fixture", Some("chat-3"))
        .unwrap();
    let frames = complete(&transport, &[ModelItem::user("Hi")]).unwrap();
    worker.join().unwrap();
    let reply = frames
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Completed(reply) => Some(reply),
            _ => None,
        })
        .unwrap();
    assert_eq!(reply.text, "OK");
}

#[test]
fn copilot_marks_agent_turns_and_vision_requests() {
    let chat = WireKind::ChatCompletions(Dialect::Plain);
    let (agent, vision) = request_context(
        &chat,
        &json!({"messages": [{"role": "user", "content": "hi"}]}).to_string(),
    );
    assert_eq!((agent, vision), (false, false));
    let (agent, vision) = request_context(
        &chat,
        &json!({"messages": [{"role": "tool", "content": "ok"}]}).to_string(),
    );
    assert_eq!((agent, vision), (true, false));
    let (agent, vision) = request_context(
        &chat,
        &json!({"messages": [{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA=="}}
        ]}]})
        .to_string(),
    );
    assert_eq!((agent, vision), (false, true));

    let messages = WireKind::AnthropicMessages;
    let (agent, vision) = request_context(
        &messages,
        &json!({"messages": [{"role": "user", "content": [
            {"type": "tool_result", "content": [
                {"type": "image", "source": {"type": "base64"}}
            ]}
        ]}]})
        .to_string(),
    );
    assert_eq!((agent, vision), (true, true));
    let (agent, vision) = request_context(
        &messages,
        &json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "hi"}
        ]}]})
        .to_string(),
    );
    assert_eq!((agent, vision), (false, false));

    let responses = WireKind::OpenAiResponses;
    let (agent, vision) = request_context(
        &responses,
        &json!({"input": [{"role": "user", "content": [
            {"type": "input_image", "image_url": "data:image/png;base64,AA=="}
        ]}]})
        .to_string(),
    );
    assert_eq!((agent, vision), (false, true));
    let (agent, vision) = request_context(
        &responses,
        &json!({"input": [{"type": "function_call_output", "output": "ok"}]}).to_string(),
    );
    assert_eq!((agent, vision), (true, false));
}
