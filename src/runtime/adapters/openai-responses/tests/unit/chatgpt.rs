//! Loopback tests of the public adapter and pinned App Server exchange.

use std::{
    sync::{Arc, Mutex},
    thread,
};

use serde_json::{Value, json};
use syzygy_runtime_contracts::{
    OutputChannel, OutputDelta,
    model::{ErrorKind, FileRef, ModelReply, Part, ToolCall, ToolInput, ToolOutput, ToolResult},
};
use tiny_http::{Header, Response, Server};

use super::*;
use crate::fixtures::*;

/// One explicitly requested turn through the app's native transport.
/// Uses no repository input, conversation data or tools.
#[test]
#[ignore = "uses the signed-in account and consumes plan usage"]
fn live_codex_backend() {
    let model = std::env::var("SYZYGY_LIVE_CODEX_MODEL")
        .expect("set SYZYGY_LIVE_CODEX_MODEL to run this live check");
    let client = ChatGpt::for_backend(Backend::Codex).unwrap();
    let accounts = AccountStore::default_location().unwrap();
    let catalog = accounts.models(&client);
    match &catalog {
        Ok(models) => eprintln!("Catalog returned {} models", models.len()),
        Err(error) => eprintln!("Catalog request failed: {error}"),
    }
    let provider =
        ResponsesProvider::new(client, accounts, &model, Settings::app_server(&model)).unwrap();
    let options = RequestOptions {
        instructions: Some("Reply concisely.".into()),
        ..Default::default()
    };
    let frames = provider
        .request(&[ModelItem::user("Reply with OK.")], &options)
        .unwrap_or_else(|e| panic!("Inference {:?}: {}", e.status, e.message));
    let (_, reply) = drain(frames);
    let reply = reply.unwrap_or_else(|e| panic!("Stream {:?}: {}", e.status, e.message));
    assert!(!reply.text.is_empty());
    eprintln!(
        "Inference stream completed via {}",
        if provider.client.native.connected() {
            "WebSocket"
        } else {
            "HTTP"
        }
    );
    assert!(catalog.is_ok());
}

/// The wire settings the captured exchange used.
fn research_settings() -> Settings {
    Settings {
        parallel_tool_calls: true,
        reasoning_summary: Some("auto".into()),
        ..Settings::default()
    }
}

fn research_options() -> RequestOptions {
    RequestOptions {
        reasoning_effort: Some("medium".into()),
        tools: vec![ToolNamespace {
            name: "research".into(),
            description: "Read retained research results".into(),
            tools: vec![Tool::Function(FunctionTool {
                name: "read_trial".into(),
                description: "Read a trial result".into(),
                strict: false,
                parameters: json!({
                    "type": "object",
                    "properties": {"trial": {"type": "string"}},
                    "required": ["trial"],
                    "additionalProperties": false
                }),
            })],
        }],
        ..RequestOptions::default()
    }
}

#[test]
fn signed_plan_session_matches_codex_http_tool_replay_and_streaming() {
    let fixture: Value = serde_json::from_str(include_str!("../codex_wire.json")).unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let client = local_client(&server);
    let browser = Arc::new(Mutex::new(None));
    let state = browser.clone();
    let expected = fixture.clone();
    let issuer = client.oauth.issuer.clone();
    let worker = thread::spawn(move || {
        grant(&server, &state, &issuer, "code", false);
        grant(&server, &state, &issuer, "refresh", false);

        let mut models = next(&server, "GET", "/v1/models");
        expect_bearer(&mut models, "fixture-access-renewed");
        assert!(
            !models
                .headers()
                .iter()
                .any(|h| h.field.equiv("chatgpt-account-id"))
        );
        reply_json(
            models,
            &json!({"models": [
                {"slug": "gpt-5.4", "display_name": "Fixture model", "visibility": "list"},
                {"slug": "hidden", "display_name": "Hidden", "visibility": "hide"}
            ]}),
        );

        for index in 0..2 {
            let mut request = next(&server, "POST", "/v1/responses");
            expect_bearer(&mut request, "fixture-access-renewed");
            assert!(
                !request
                    .headers()
                    .iter()
                    .any(|h| h.field.equiv("chatgpt-account-id"))
            );
            assert_eq!(
                request
                    .headers()
                    .iter()
                    .find(|header| header.field.equiv("accept"))
                    .unwrap()
                    .value
                    .as_str(),
                "text/event-stream"
            );
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&body).unwrap(),
                expected["requests"][index]
            );
            reply_sse(request, expected["streams"][index].as_array().unwrap());
        }
    });
    let host = HostId::default();
    let mut session = client
        .sign_in(&host, None, |url| {
            callback(url, &browser, true, CLIENT, 200);
            Ok(())
        })
        .unwrap();
    assert_eq!(session.email(), Some("fixture@example.invalid"));
    assert_eq!(session.connection_id(), CLIENT);
    assert!(session.needs_refresh());
    // Round-trip the credential record through the host's storage boundary.
    session = serde_json::from_slice(&serde_json::to_vec(&session).unwrap()).unwrap();
    // Simulate losing the process between rotation and key lookup. The
    // recovered grant must verify without a second exchange.
    crate::auth::stage(&client, &mut session).unwrap();
    session = serde_json::from_slice(&serde_json::to_vec(&session).unwrap()).unwrap();
    client.refresh(&mut session).unwrap();
    assert!(!session.needs_refresh());
    assert_eq!(client.models(&session).unwrap()[0].id, "gpt-5.4");

    let scope = session.replay_scope();
    let options = research_options();
    let settings = research_settings();
    let mut history = vec![ModelItem::user("Read the result for trial-7.")];
    let initial = crate::wire::prepare("gpt-5.4", &scope, &history, &options, &settings).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&initial.1).unwrap(),
        fixture["requests"][0]
    );
    let (first_deltas, first) = drain(client.stream(&session, initial, None).unwrap());
    let first = first.unwrap();
    assert_eq!(
        first.calls,
        vec![ToolCall {
            assignment: None,
            call_id: "call_fixture".into(),
            namespace: Some("research".into()),
            name: "read_trial".into(),
            input: ToolInput::Function {
                arguments: r#"{"trial":"trial-7"}"#.into()
            },
        }]
    );
    assert_eq!(
        first_deltas[0],
        OutputDelta {
            channel: OutputChannel::Reasoning,
            text: "Looking up the trial.".into(),
        }
    );
    let first: ModelReply = serde_json::from_slice(&serde_json::to_vec(&first).unwrap()).unwrap();
    history.push(ModelItem::Assistant {
        reply: first,
        results: vec![ToolResult {
            call_id: "call_fixture".into(),
            output: ToolOutput::text(r#"{"passed":true}"#),
        }],
    });
    let request = crate::wire::prepare("gpt-5.4", &scope, &history, &options, &settings).unwrap();
    let (deltas, final_response) = drain(client.stream(&session, request, None).unwrap());
    let final_response = final_response.unwrap();
    assert!(
        deltas
            .iter()
            .all(|delta| delta.channel == OutputChannel::Text)
    );
    let text: Vec<_> = deltas.into_iter().map(|delta| delta.text).collect();
    assert_eq!(json!(text), fixture["text_deltas"]);
    assert_eq!(final_response.text, "Trial seven passed.");
    let usage = final_response.usage.unwrap();
    assert_eq!(usage.input_tokens, Some(42));
    assert_eq!(usage.output_tokens, Some(11));
    assert_eq!(usage.total_tokens, Some(53));
    assert_eq!(usage.cached_input_tokens, Some(12));
    assert_eq!(usage.reasoning_tokens, Some(4));
    assert_eq!(
        final_response.replay["usage"]["input_tokens_details"]["cached_tokens"],
        12
    );
    worker.join().unwrap();
}

#[test]
fn missing_content_type_requires_a_created_event_and_a_completed_reply() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let client = local_client(&server);
    let issuer = client.oauth.issuer.clone();
    let browser = Arc::new(Mutex::new(None));
    let state = browser.clone();
    let worker = thread::spawn(move || {
        grant(&server, &state, &issuer, "code", false);
        let created = json!({"type":"response.created","response":{"id":"resp_fixture"}});
        let completed = json!({
            "type":"response.completed",
            "response":{
                "id":"resp_fixture",
                "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"READY"}]}]
            }
        });
        let full = sse(&[created.clone(), completed.clone()]);
        for (body, content_type) in [
            (full.clone(), None),
            (sse(&[created]), None),
            (sse(&[completed]), None),
            (r#"{"detail":"This is JSON, not a stream"}"#.into(), None),
            (full, Some("application/json")),
        ] {
            let mut request = next(&server, "POST", "/v1/responses");
            expect_bearer(&mut request, "fixture-access");
            let mut response = Response::from_data(body.into_bytes());
            if let Some(content_type) = content_type {
                response =
                    response.with_header(Header::from_bytes("Content-Type", content_type).unwrap());
            }
            request.respond(response).unwrap();
        }
    });
    let session = client
        .sign_in(&HostId::default(), None, |url| {
            callback(url, &browser, false, CLIENT, 200);
            Ok(())
        })
        .unwrap();
    let request = crate::wire::prepare(
        "gpt-6.2-sol",
        &session.replay_scope(),
        &[ModelItem::user("Reply READY.")],
        &RequestOptions::default(),
        &Settings::default(),
    )
    .unwrap();
    let respond = || {
        let stream = client.stream(&session, request.clone(), None)?;
        let (deltas, reply) = drain(stream);
        assert!(deltas.is_empty(), "unexpected output delta");
        reply
    };

    assert_eq!(respond().unwrap().text, "READY");
    assert!(respond().unwrap_err().is_transient());
    let unannounced = respond().unwrap_err();
    assert_eq!(unannounced.kind, ErrorKind::Invalid);
    assert!(
        unannounced
            .message
            .contains("must start with response.created")
    );
    assert!(respond().unwrap_err().is_transient());
    let mislabelled = respond().unwrap_err();
    assert_eq!(mislabelled.kind, ErrorKind::Invalid);
    assert!(mislabelled.message.contains("unexpected content type"));
    worker.join().unwrap();
}

#[test]
fn sign_in_rejects_wrong_nonce_and_missing_plan_grant() {
    for missing_scope in [false, true] {
        let server = Server::http("127.0.0.1:0").unwrap();
        let client = local_client(&server);
        let browser = Arc::new(Mutex::new(None));
        let state = browser.clone();
        let issuer = client.oauth.issuer.clone();
        let worker = thread::spawn(move || {
            grant(&server, &state, &issuer, "wrong_nonce", missing_scope);
        });
        let result = client.sign_in(&HostId::default(), None, |url| {
            callback(url, &browser, false, CLIENT, 400);
            Ok(())
        });
        assert!(matches!(result, Err(Error::SignIn(_))));
        worker.join().unwrap();
    }
}

#[test]
fn codex_denial_is_an_auth_error_without_a_public_retry() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let client = loopback_client(server.server_addr(), Backend::Codex);
    let worker = thread::spawn(move || {
        let mut request = next(&server, "POST", "/backend-api/codex/responses");
        expect_bearer(&mut request, "fixture-access");
        let refusal = json!({"error":{"code":"no_matching_rule","message":"sensitive data"}});
        request
            .respond(Response::from_string(refusal.to_string()).with_status_code(401))
            .unwrap();
        assert!(
            server
                .recv_timeout(Duration::from_millis(100))
                .unwrap()
                .is_none()
        );
    });
    let grant = Access {
        scope: "fixture".into(),
        token: "fixture-access".into(),
        workspace: Some("workspace".into()),
    };
    let error = client.post(&grant, "{}".into(), None).err().unwrap();
    let error = ProviderError::from(error);
    assert_eq!(error.status, Some(401));
    assert_eq!(error.kind, ErrorKind::Auth);
    assert!(error.message.contains("no_matching_rule"));
    assert!(!error.message.contains("sensitive data"));
    worker.join().unwrap();
}

#[test]
fn refused_http_requests_keep_usage_and_omit_the_error_body() {
    let body =
        br#"{"error":{"code":"content_filter","message":"internal"},"usage":{"input_tokens":12}}"#;
    let error = check_status(
        reqwest::StatusCode::BAD_REQUEST,
        reqwest::header::HeaderMap::new(),
        &body[..],
    )
    .unwrap_err();
    let error = ProviderError::from(error);
    assert_eq!(error.kind, ErrorKind::Filtered);
    assert_eq!(error.status, Some(400));
    assert_eq!(error.usage.unwrap().input_tokens, Some(12));
    assert_eq!(*error.evidence, json!({"usage":{"input_tokens":12}}));
}

#[test]
fn failed_or_interrupted_stream_never_returns_a_completion() {
    let scope = fixture_session().replay_scope();
    let request = crate::wire::prepare(
        "gpt-5.4",
        &scope,
        &[ModelItem::user("Produce a result.")],
        &RequestOptions::default(),
        &Settings::default(),
    )
    .unwrap();
    let delta = json!({"type": "response.output_text.delta", "delta": "partial"});
    for event in [
        json!({"type":"error","code":"server_is_overloaded"}),
        json!({"type":"error","error":{"code":"server_is_overloaded"}}),
        json!({"type":"response.failed","response":{"error":{"code":"server_is_overloaded"}}}),
    ] {
        let bytes = sse(&[event]);
        let (_, result) = drain(crate::stream::decode(bytes.as_bytes(), &request.0));
        let error = result.unwrap_err();
        assert!(error.is_transient());
        assert_eq!(error.status, None);
        assert_eq!(error.evidence["code"], "server_is_overloaded");
    }
    let bytes = sse(&[json!({"type":"error","code":"server_is_overloaded",
        "headers":{"retry-after":"12"}})]);
    let (_, result) = drain(crate::stream::decode(bytes.as_bytes(), &request.0));
    assert_eq!(
        result.unwrap_err().kind,
        ErrorKind::Transient {
            retry_after: Some(std::time::Duration::from_secs(12))
        }
    );
    for (event, code, kind) in [
        (
            "response.failed",
            "server_error",
            ErrorKind::Transient { retry_after: None },
        ),
        (
            "response.failed",
            "rate_limit_exceeded",
            ErrorKind::Transient { retry_after: None },
        ),
        (
            "response.failed",
            "subscription_sharing_usage_limit_exceeded",
            ErrorKind::Rejected,
        ),
        (
            "response.incomplete",
            "max_output_tokens",
            ErrorKind::Truncated,
        ),
        ("response.incomplete", "content_filter", ErrorKind::Filtered),
        ("response.completed", "content_filter", ErrorKind::Filtered),
    ] {
        let mut response = json!({"id":"resp","usage":{"input_tokens":7,"output_tokens":5},
            "output":[{"type":"function_call","name":"not-a-complete-call"}]});
        if event == "response.failed" {
            response["error"] = json!({"code":code});
        } else {
            response["status"] = "incomplete".into();
            response["incomplete_details"] = json!({"reason":code});
        }
        let failure = json!({"type":event,"response":response});
        let bytes = sse(&[delta.clone(), failure]);
        let (deltas, result) = drain(crate::stream::decode(bytes.as_bytes(), &request.0));
        let error = result.unwrap_err();
        assert_eq!(error.kind, kind);
        assert_eq!(error.evidence["code"], code);
        assert_eq!(error.evidence["usage"]["input_tokens"], 7);
        assert_eq!(error.usage.unwrap().total_tokens, Some(12));
        assert_eq!(deltas.len(), 1);
    }
    let start =
        json!({"type":"response.created","response":{"id":"resp","usage":{"input_tokens":7}}});
    let cutoff = sse(&[start, delta]);
    let (deltas, result) = drain(crate::stream::decode(cutoff.as_bytes(), &request.0));
    let error = result.unwrap_err();
    assert!(error.is_transient());
    assert_eq!(error.usage.unwrap().input_tokens, Some(7));
    assert_eq!(deltas.len(), 1);
}

#[test]
fn empty_terminal_output_uses_completed_search_items_in_order() {
    let scope = fixture_session().replay_scope();
    let (binding, _) = crate::wire::prepare(
        "gpt-5.4",
        &scope,
        &[ModelItem::user("Search")],
        &RequestOptions::default(),
        &Settings::default(),
    )
    .unwrap();
    let decode = |events: &[Value]| {
        let bytes = sse(events);
        drain(crate::stream::decode(bytes.as_bytes(), &binding)).1
    };
    let search = json!({"type":"web_search_call","id":"search","status":"completed"});
    let answer = json!({"type":"message","id":"answer","role":"assistant",
        "content":[{"type":"output_text","text":"Source: https://example.org/"}]});
    let first = json!({"type":"response.output_item.done","output_index":0,"item":search});
    let second = json!({"type":"response.output_item.done","output_index":1,"item":answer});
    let completed = json!({"type":"response.completed","response":{"id":"r1","output":[],"usage":{"output_tokens":7}}});
    let reply = decode(&[first.clone(), second.clone(), completed.clone()]).unwrap();
    assert_eq!(reply.text, "Source: https://example.org/");
    assert!(reply.calls.is_empty());
    assert_eq!(
        crate::wire::native_output(&binding, &reply).unwrap(),
        &[search, answer]
    );
    assert_eq!(reply.usage.unwrap().output_tokens, Some(7));
    assert!(decode(&[second, completed.clone()]).is_err());
    assert!(decode(&[first.clone(), first, completed]).is_err());

    let call = json!({"type":"function_call","call_id":"c","name":"lookup","arguments":"{}"});
    let done = json!({"type":"response.output_item.done","output_index":0,"item":call});
    let mut changed = call;
    changed["arguments"] = json!(r#"{"changed":true}"#);
    let conflict = json!({"type":"response.completed","response":{"id":"r2","output":[changed]}});
    assert!(decode(&[done, conflict]).is_err());
}

#[test]
fn a_completed_assistant_refusal_is_an_answer() {
    let scope = fixture_session().replay_scope();
    let request = crate::wire::prepare(
        "gpt-5.4",
        &scope,
        &[ModelItem::user("Hi")],
        &RequestOptions::default(),
        &Settings::default(),
    )
    .unwrap();
    let completed = json!({"type":"response.completed","response":{"id":"resp",
        "status":"completed","usage":{"output_tokens":2},
        "output":[{"type":"message","content":[{"type":"refusal","refusal":"No."}]}]}});
    let bytes = sse(&[completed]);
    let (_, result) = drain(crate::stream::decode(bytes.as_bytes(), &request.0));
    let reply = result.unwrap();
    assert_eq!(reply.text, "No.");
    assert_eq!(reply.usage.unwrap().output_tokens, Some(2));
}

#[test]
fn parallel_function_and_custom_results_replay_in_provider_call_order() {
    let scope = fixture_session().replay_scope();
    let mut history = vec![
        ModelItem::Developer("Use the available research tools.".into()),
        ModelItem::user("Look up and label the trial."),
    ];
    let options = RequestOptions::default();
    let settings = Settings::default();
    let prepare = |model: &str, scope: &str, history: &[ModelItem]| {
        crate::wire::prepare(model, scope, history, &options, &settings)
    };
    let request = prepare("gpt-5.4", &scope, &history).unwrap();
    let output = json!([
        {"type":"function_call","call_id":"p1","name":"lookup","namespace":"research","arguments":"{}"},
        {"type":"custom_tool_call","call_id":"p2","name":"label","namespace":"research","input":"flag trial 7"}
    ]);
    let events = sse(&[
        json!({"type":"response.output_item.done","output_index":0,"item":output[0]}),
        json!({"type":"response.output_item.done","output_index":1,"item":output[1]}),
        json!({"type":"response.completed","response":{"id":"r1"}}),
    ]);
    let (_, completion) = drain(crate::stream::decode(events.as_bytes(), &request.0));
    let completion = completion.unwrap();
    // A failed result with data reads as text; one with an image as items.
    let labeled = ToolOutput {
        preserve_parts: false,
        parts: vec![
            Part::Text {
                text: "Not labeled.".into(),
            },
            Part::Json {
                value: json!({"flag": 7}),
            },
        ],
        error: true,
    };
    let found = ToolOutput {
        preserve_parts: false,
        parts: vec![
            Part::Text {
                text: "found".into(),
            },
            Part::Image {
                media_type: "image/png".into(),
                data: "iVBORw0KGgo=".into(),
            },
        ],
        error: false,
    };
    let mut results = vec![
        ToolResult {
            call_id: "p2".into(),
            output: labeled,
        },
        ToolResult {
            call_id: "p1".into(),
            output: found,
        },
    ];
    history.push(ModelItem::Assistant {
        reply: completion.clone(),
        results: results.clone(),
    });
    assert!(prepare("gpt-5.4", &scope, &history).is_err());
    results.reverse();
    history.pop();
    history.push(ModelItem::Assistant {
        reply: completion,
        results,
    });
    let next = prepare("gpt-5.4", &scope, &history).unwrap();
    // Hosts audit exactly the bytes the provider sends, without signing in.
    let audited = request_body("gpt-5.4", &scope, &history, &options, &settings).unwrap();
    assert_eq!(audited, next.1);
    let foreign = request_body("gpt-5.4", "another_account", &history, &options, &settings);
    assert!(
        foreign
            .unwrap_err()
            .message
            .contains("another ChatGPT account")
    );
    assert!(prepare("another_model", &scope, &history).is_err());
    let body: Value = serde_json::from_str(&next.1).unwrap();
    let input = body["input"].as_array().unwrap();
    assert_eq!(input[2..4], *output.as_array().unwrap());
    assert_eq!(
        input[4],
        json!({"type":"function_call_output","call_id":"p1","output":[
            {"type":"input_text","text":"found"},
            {"type":"input_image","image_url":"data:image/png;base64,iVBORw0KGgo="}]})
    );
    assert_eq!(
        input[5],
        json!({"type":"custom_tool_call_output","call_id":"p2",
            "output":"Not labeled.\n{\"flag\":7}"})
    );
    // A terminal provider event reusing a previous ID fails before callers receive a dispatchable reply.
    let reused = syzygy_runtime_contracts::model::checked_stream(
        &history,
        crate::stream::decode(events.as_bytes(), &next.0),
    );
    assert_eq!(drain(reused).1.unwrap_err().kind, ErrorKind::Invalid);
}

#[test]
fn requests_are_checked_against_its_capabilities() {
    let home = tempfile::tempdir().unwrap();
    let accounts = AccountStore::at(home.path()).unwrap();
    accounts.save(&fixture_session()).unwrap();
    let provider = ResponsesProvider::new(
        ChatGpt::new().unwrap(),
        accounts,
        "gpt-5.4",
        Settings::default(),
    )
    .unwrap();
    assert!(provider.support().freeform_tools);
    let scope = fixture_session().replay_scope();
    let history = [ModelItem::user("Patch the trial.")];
    let body = |options: &RequestOptions| {
        request_body("gpt-5.4", &scope, &history, options, &Settings::default())
    };

    let mut custom = research_options();
    custom.tools[0].tools.push(Tool::Custom {
        name: "patch".into(),
        description: "Apply a patch".into(),
        format: None,
    });
    custom.tool_choice = ToolChoice::Required;
    custom.instructions = Some("Patch only what was asked.".into());
    custom.output_format = Some(OutputFormat::JsonSchema {
        name: "patch_result".into(),
        description: None,
        schema: json!({"type":"object"}),
        strict: Some(true),
    });
    let sent: Value = serde_json::from_str(&body(&custom).unwrap()).unwrap();
    assert_eq!(sent["tool_choice"], "required");
    assert_eq!(
        sent["input"][0],
        json!({"type":"message","role":"developer",
            "content":[{"type":"input_text","text":"Patch only what was asked."}]})
    );
    assert_eq!(
        sent["text"]["format"],
        json!({"type":"json_schema","name":"patch_result","schema":{"type":"object"},"strict":true})
    );

    let mut duplicated = research_options();
    let read = duplicated.tools[0].tools[0].clone();
    duplicated.tools[0].tools.push(read);
    let limited = RequestOptions {
        max_output_tokens: Some(64),
        ..research_options()
    };
    for refused in [duplicated, limited] {
        assert_eq!(body(&refused).unwrap_err().kind, ErrorKind::Invalid);
    }
}

#[test]
fn user_input_carries_images_pdfs_and_text_documents_inline() {
    let history = [ModelItem::User(vec![
        Part::Text {
            text: "Compare.".into(),
        },
        Part::Image {
            media_type: "image/jpeg".into(),
            data: "/9j/4A==".into(),
        },
        Part::Document {
            media_type: "application/pdf".into(),
            data: "JVBERi0xLjc=".into(),
            name: None,
        },
        Part::Document {
            media_type: "text/plain".into(),
            data: "cnVucyA9IDM=".into(),
            name: Some("notes.txt".into()),
        },
        Part::File(FileRef {
            sha256: "0".repeat(64),
            media_type: "image/png".into(),
            size: 4,
            name: None,
        }),
    ])];
    let body = request_body(
        "gpt-5.4",
        "account",
        &history,
        &RequestOptions::default(),
        &Settings::default(),
    )
    .unwrap();
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body["input"][0],
        json!({"type":"message","role":"user","content":[
            {"type":"input_text","text":"Compare."},
            {"type":"input_image","image_url":"data:image/jpeg;base64,/9j/4A=="},
            {"type":"input_file","filename":"document.pdf",
                "file_data":"data:application/pdf;base64,JVBERi0xLjc="},
            {"type":"input_text","text":"File \"notes.txt\":\nruns = 3"},
            {"type":"input_text","text":"[image/png file not shown]"},
        ]}),
        "a request without the host's files names a stored file instead"
    );
}

/// Top-level tools go on the wire by their own names, as Codex sends its
/// native tools, and a free-form tool keeps its grammar.
#[test]
fn top_level_tools_go_by_their_own_names() {
    let grammar = json!({"type": "grammar", "syntax": "lark", "definition": "start: /.+/"});
    let options = RequestOptions {
        tools: vec![ToolNamespace {
            name: String::new(),
            description: String::new(),
            tools: vec![
                Tool::Function(FunctionTool {
                    name: "exec_command".into(),
                    description: "Run a command.".into(),
                    parameters: json!({"type": "object", "properties": {"cmd": {"type": "string"}}}),
                    strict: false,
                }),
                Tool::Custom {
                    name: "apply_patch".into(),
                    description: "Edit files.".into(),
                    format: Some(grammar.clone()),
                },
            ],
        }],
        ..RequestOptions::default()
    };
    let history = [ModelItem::user("Patch it.")];
    let request =
        crate::wire::prepare("gpt-5.5", "scope", &history, &options, &research_settings()).unwrap();
    let body: Value = serde_json::from_str(&request.1).unwrap();
    assert_eq!(
        body["tools"],
        json!([
            {"type": "function", "name": "exec_command", "description": "Run a command.",
             "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}},
             "strict": false},
            {"type": "custom", "name": "apply_patch", "description": "Edit files.",
             "format": grammar},
        ])
    );
}

/// The body Codex rust-v0.179.0 sends for gpt-5.5, apart from the prompt,
/// tools and conversation the harness supplies.
#[test]
fn codex_settings_match_the_pinned_capture() {
    let mut captured: Value = serde_json::from_str(include_str!(
        "../../../../../definitions/harness/tests/fixtures/codex-rust-v0.179.0/gpt-5.5.json"
    ))
    .unwrap();
    let options = RequestOptions {
        reasoning_effort: Some("medium".into()),
        ..RequestOptions::default()
    };
    let settings = Settings::codex("gpt-5.5");
    let history = [ModelItem::user("Hi")];
    let request = crate::wire::prepare("gpt-5.5", "scope", &history, &options, &settings).unwrap();
    let mut body: Value = serde_json::from_str(&request.1).unwrap();
    for sent in [&mut captured, &mut body] {
        let sent = sent.as_object_mut().unwrap();
        for supplied in ["input", "tools", "tool_choice"] {
            sent.remove(supplied);
        }
    }
    assert_eq!(body, captured);
}

#[test]
fn subscription_effort_is_request_scoped_even_for_previously_saved_changes() {
    let options = RequestOptions {
        reasoning_effort: Some("medium".into()),
        ..RequestOptions::default()
    };
    let body = |model: &str, history: &[ModelItem]| -> Value {
        let settings = Settings::codex(model);
        let request = crate::wire::prepare(model, "scope", history, &options, &settings).unwrap();
        serde_json::from_str(&request.1).unwrap()
    };
    let said = |text: &str| ModelItem::Assistant {
        reply: ModelReply {
            id: "reply".into(),
            text: text.into(),
            calls: vec![],
            usage: None,
            replay: Value::Null,
        },
        results: vec![],
    };
    let model = "gpt-6.3-astra";
    let mut history = vec![ModelItem::user("first")];
    let first = body(model, &history);
    assert_eq!(first["reasoning"]["effort"], "medium");
    assert_eq!(first["input"].as_array().unwrap().len(), 1);
    history.extend([
        said("One."),
        ModelItem::user("second"),
        ModelItem::Reasoning("low".into()),
        ModelItem::Reasoning("high".into()),
    ]);
    let second = body(model, &history);
    assert_eq!(second["reasoning"]["effort"], "high");
    assert_eq!(second["input"], body(model, &history[..3])["input"]);
    assert_eq!(second["input"].as_array().unwrap().len(), 3);
    assert_eq!(second["input"][0], first["input"][0]);

    let other = body("gpt-5.5", &[ModelItem::user("first")]);
    assert_eq!(other["input"].as_array().unwrap().len(), 1);
}

#[test]
fn refusal_reports_the_parameter_path_without_echoing_sensitive_details() {
    for (param, show) in [
        ("input", true),
        ("tools[0].type", true),
        ("do not echo this", false),
    ] {
        let response=json!({"error":{"code":"subscription_sharing_unsupported_capability","param":param,"message":"private prompt"}}).to_string();
        let error = check_status(
            reqwest::StatusCode::BAD_REQUEST,
            header::HeaderMap::new(),
            response.as_bytes(),
        )
        .unwrap_err();
        let error = ProviderError::from(error);
        assert_eq!(error.status, Some(400));
        assert_eq!(error.kind, ErrorKind::Rejected);
        assert!(
            error
                .message
                .contains("subscription_sharing_unsupported_capability")
        );
        assert_eq!(error.message.contains(param), show);
        assert!(!error.message.contains("private prompt"));
    }
}

#[test]
fn fast_requests_use_the_priority_tier() {
    let options = RequestOptions {
        fast: true,
        ..RequestOptions::default()
    };
    let history = [ModelItem::user("Hi")];
    let settings = Settings::default();
    let request =
        crate::wire::prepare("gpt-6-sol", "scope", &history, &options, &settings).unwrap();
    let body: Value = serde_json::from_str(&request.1).unwrap();
    assert_eq!(body["service_tier"], "priority");
}

#[test]
fn a_reply_may_take_longer_than_the_wait_for_each_part() {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = ChatGpt::with_idle(Backend::ChatGpt, Duration::from_secs(1)).unwrap();
    client.api = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.read(&mut [0; 65_536]).unwrap();
        let head =
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
        stream.write_all(head.as_bytes()).unwrap();
        let mut send = |event: Value| stream.write_all(sse(&[event]).as_bytes()).unwrap();
        send(json!({"type": "response.created", "response": {"id": "resp"}}));
        for n in 0..8 {
            send(json!({"type": "response.output_text.delta", "delta": n.to_string()}));
            thread::sleep(Duration::from_millis(250));
        }
        let text = json!({"type": "output_text", "text": "01234567"});
        let message = json!({"type": "message", "id": "m", "role": "assistant", "content": [text]});
        send(json!({"type": "response.completed", "response": {
            "id": "resp", "status": "completed", "output": [message],
        }}));
    });
    let mut session = serde_json::to_value(fixture_session()).unwrap();
    session["expires_at"] = u64::MAX.into();
    let session: Session = serde_json::from_value(session).unwrap();
    let request = crate::wire::prepare(
        "gpt-5.4",
        &session.replay_scope(),
        &[ModelItem::user("Count.")],
        &RequestOptions::default(),
        &Settings::default(),
    )
    .unwrap();
    let (deltas, reply) = drain(client.stream(&session, request, None).unwrap());
    assert_eq!(reply.unwrap().text, "01234567");
    assert_eq!(deltas.len(), 8);
    server.join().unwrap();
}

#[test]
fn expired_websocket_cursors_are_retryable_but_invalid_requests_are_not() {
    for (code, expected) in [
        ("previous_response_not_found", true),
        ("websocket_connection_limit_reached", true),
        ("unknown_field", false),
    ] {
        let error = ProviderError::from(Error::Http {
            status: 400,
            code: Some(code.into()),
            param: None,
            retry_after: None,
            usage: None,
        });
        assert_eq!(error.is_transient(), expected);
    }
}

#[test]
fn familiar_names_do_not_select_script_mode_and_hosted_collisions_are_rejected() {
    let history = [ModelItem::user("test")];
    let mut options = RequestOptions {
        tools: vec![ToolNamespace {
            name: String::new(),
            description: String::new(),
            tools: vec![Tool::Custom {
                name: "exec".into(),
                description: "ordinary".into(),
                format: None,
            }],
        }],
        ..Default::default()
    };
    let render = |options: &RequestOptions| {
        crate::wire::render(
            "gpt-5.5",
            "scope",
            &history,
            options,
            &crate::Settings::app_server("gpt-5.5"),
        )
    };
    let (_, body) = render(&options).unwrap();
    assert_eq!(body["tools"][0]["name"], "exec");
    assert!(body["reasoning"].get("context").is_none());
    options.tools[0].tools.push(Tool::Custom {
        name: "web_search".into(),
        description: "local".into(),
        format: None,
    });
    options
        .provider_tools
        .push(syzygy_runtime_contracts::model::ProviderTool::WebSearch {
            allowed_domains: vec![],
            blocked_domains: vec![],
        });
    assert!(render(&options).is_err());
}

#[test]
fn direct_collaboration_needs_an_explicit_plaintext_marker() {
    use syzygy_runtime_contracts::model::{Assignment, ProviderBinding};
    let binding = ProviderBinding {
        provider: "test".into(),
        account: "mock".into(),
        model_id: "mock".into(),
    };
    for name in [
        "spawn_agent",
        "send_message",
        "followup_task",
        "custom_task",
    ] {
        for (marker, expected) in [
            (None, Assignment::Encrypted),
            (Some(json!(null)), Assignment::Encrypted),
            (Some(json!(["message"])), Assignment::Encrypted),
            (Some(json!([])), Assignment::Plaintext),
        ] {
            let mut item = json!({"type":"function_call","name":name,"namespace":"collaboration","call_id":"call","arguments":"{}"});
            if let Some(value) = marker {
                item["encrypted_function_args"] = value;
            }
            let declared = syzygy_runtime_contracts::model::AssignmentTool {
                namespace: Some("collaboration".into()),
                name: name.into(),
            };
            let ordinary =
                crate::wire::reply(&binding, "r".into(), vec![item.clone()], None, &[]).unwrap();
            assert_eq!(ordinary.calls[0].assignment, None);
            let reply =
                crate::wire::reply(&binding, "r".into(), vec![item], None, &[declared]).unwrap();
            crate::wire::native_output(&binding, &reply).unwrap();
            assert_eq!(reply.calls[0].assignment, Some(expected));
        }
    }
}

#[test]
fn opaque_assignments_only_appear_in_an_encrypted_agent_block() {
    let payload = Part::TaskPayload {
        text: "opaque-fixture".into(),
    };
    let history = [ModelItem::Agent {
        author: "/root".into(),
        recipient: "/root/helper".into(),
        parts: vec![
            Part::Text {
                text: "Task header".into(),
            },
            payload.clone(),
        ],
    }];
    for settings in [Settings::default(), Settings::app_server("gpt-6.3-astra")] {
        let options = RequestOptions::default();
        let body = request_body("gpt-6.3-astra", "mock", &history, &options, &settings).unwrap();
        let request: Value = serde_json::from_str(&body).unwrap();
        let item = &request["input"][0];
        assert_eq!(item["type"], "agent_message");
        assert_eq!(
            item["content"][1],
            json!({"type":"encrypted_content","encrypted_content":"opaque-fixture"})
        );
        assert_eq!(body.matches("opaque-fixture").count(), 1);
        assert!(
            request_body(
                "gpt-6.3-astra",
                "mock",
                &[ModelItem::User(vec![payload.clone()])],
                &options,
                &settings
            )
            .is_err()
        );
    }
}
