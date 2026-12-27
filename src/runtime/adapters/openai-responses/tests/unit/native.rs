use super::*;
use crate::{
    Settings,
    fixtures::{drain, loopback_client},
};
use std::{net::TcpListener, thread};
use syzygy_runtime_contracts::model::{ModelItem, RequestOptions};

fn send(client: &ChatGpt, items: &[ModelItem]) -> ResponseStream {
    try_send(client, items).unwrap()
}
fn try_send(client: &ChatGpt, items: &[ModelItem]) -> Result<ResponseStream, Error> {
    let options = RequestOptions {
        instructions: Some("Test instructions".into()),
        ..Default::default()
    };
    send_with_options(client, items, &options)
}
fn send_with_options(
    client: &ChatGpt,
    items: &[ModelItem],
    options: &RequestOptions,
) -> Result<ResponseStream, Error> {
    send_authorized(client, items, options, "test")
}

fn send_authorized(
    client: &ChatGpt,
    items: &[ModelItem],
    options: &RequestOptions,
    token: &str,
) -> Result<ResponseStream, Error> {
    let model = "gpt-6.3-astra";
    let (binding, payload) = crate::wire::render(
        model,
        "fixture",
        items,
        options,
        &Settings::app_server(model),
    )
    .unwrap();
    let grant = Access {
        scope: "fixture".into(),
        token: token.into(),
        workspace: Some("test".into()),
    };
    client
        .native
        .stream(client, &grant, payload, None, &binding)
}

type Peer = WebSocket<TcpStream>;
fn read(peer: &mut Peer) -> Value {
    let request: Value = serde_json::from_str(peer.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(request["type"], "response.create");
    assert!(request.get("stream").is_none());
    request
}

fn complete(peer: &mut Peer, id: &str, output: Value) {
    let event = json!({"type":"response.completed","response":{"id":id,"output":output}});
    peer.send(Message::Text(event.to_string().into())).unwrap();
}

fn accept(listener: &TcpListener) -> Peer {
    let stream = listener.accept().unwrap().0;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut peer = tungstenite::accept(stream).unwrap();
    let warm = read(&mut peer);
    assert_eq!(warm["generate"], false);
    assert!(!warm["input"].as_array().unwrap().is_empty());
    complete(&mut peer, "warm", json!([]));
    let first = read(&mut peer);
    assert_eq!(first["previous_response_id"], "warm");
    assert_eq!(first["input"], json!([]));
    assert!(first.get("generate").is_none());
    peer
}

#[test]
fn prewarm_surfaces_throttling_and_never_repeats_unexpected_output() {
    for status in [429, 200] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = loopback_client(listener.local_addr().unwrap(), Backend::Codex);
        let server = thread::spawn(move || {
            let mut peer = tungstenite::accept(listener.accept().unwrap().0).unwrap();
            assert_eq!(read(&mut peer)["generate"], false);
            if status == 429 {
                let event = json!({"type":"error","status":429,"headers":{"retry-after":"7"},"error":{"code":"rate_limit_exceeded"}});
                peer.send(Message::Text(event.to_string().into())).unwrap();
            } else {
                complete(
                    &mut peer,
                    "unexpected",
                    json!([{"type":"message","role":"assistant","content":[]}]),
                );
            }
        });
        let result = try_send(&client, &[ModelItem::user("test")]);
        server.join().unwrap();
        if status == 429 {
            assert!(
                matches!(result,Err(Error::Http{status:429,retry_after:Some(t),..}) if t==Duration::from_secs(7))
            );
        } else {
            assert!(matches!(
                result,
                Err(Error::Invalid("Generation during WebSocket prewarm"))
            ));
        }
    }
}

#[test]
fn rotating_the_grant_requires_a_new_handshake() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = loopback_client(listener.local_addr().unwrap(), Backend::Codex);
    let server = thread::spawn(move || {
        for id in ["first", "second"] {
            let mut peer = accept(&listener);
            complete(
                &mut peer,
                id,
                json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"OK"}]}]),
            );
        }
    });
    for token in ["first", "second"] {
        let stream = send_authorized(
            &client,
            &[ModelItem::user("test")],
            &RequestOptions::default(),
            token,
        )
        .unwrap();
        assert_eq!(drain(stream).1.unwrap().id, token);
    }
    server.join().unwrap();
}

#[test]
fn continuation_requires_identical_options_and_history() {
    let payload = json!({"input":[1,2,3],"model":"foo","tools":["read"]});
    let (_, prefix) = create(payload.clone(), None).unwrap();
    let cursor = prefix.finish("prior".into());
    for mut body in [
        json!({"input":[1],"model":"foo","tools":["read"]}),
        json!({"input":[1,3,2,4],"model":"foo","tools":["read"]}),
        json!({"input":[1,2,3,4],"model":"foo","tools":["write"]}),
    ] {
        let (sent, _) = create(body.clone(), Some(&cursor)).unwrap();
        assert!(sent.get("previous_response_id").is_none());
        assert_eq!(sent["input"], body["input"].take());
    }
}

#[test]
fn warm_connection_survives_a_hosted_search_and_rebases_on_checkpoint() {
    use crate::fixtures::{next, reply_sse};
    use syzygy_runtime_contracts::model::ProviderTool;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = loopback_client(listener.local_addr().unwrap(), Backend::Codex);
    let server = thread::spawn(move || {
        let mut peer = accept(&listener);
        let output = json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"OK"}]}]);
        complete(&mut peer, "first", output.clone());

        // A hosted search must neither inherit nor replace the main exchange.
        let http = tiny_http::Server::from_listener(listener, None).unwrap();
        let mut search = next(&http, "POST", "/backend-api/codex/responses");
        let body: Value = serde_json::from_reader(search.as_reader()).unwrap();
        assert!(body.get("previous_response_id").is_none());
        assert_eq!(body["input"].as_array().unwrap().len(), 1);
        assert!(body["input"].to_string().contains("public query"));
        assert_eq!(body["tools"][0]["type"], "web_search");
        assert_eq!(
            body["tools"][0]["filters"]["allowed_domains"],
            json!(["example.org"])
        );
        reply_sse(
            search,
            &[
                json!({"type":"response.output_item.done","output_index":0,"item":output[0]}),
                json!({"type":"response.completed","response":{"id":"search","output":[]}}),
            ],
        );
        let next = read(&mut peer);
        assert_eq!(next["previous_response_id"], "first");
        assert_eq!(next["input"].as_array().unwrap().len(), 1);
        assert!(next["input"].to_string().contains("second prompt"));
        complete(&mut peer, "second", output.clone());
        let reset = read(&mut peer);
        assert!(reset.get("previous_response_id").is_none());
        assert!(reset["input"].to_string().contains("new checkpoint"));
        complete(&mut peer, "third", output);
    });
    let mut history = vec![ModelItem::user("first prompt")];
    let first = drain(send(&client, &history)).1.unwrap();
    assert_eq!(first.text, "OK");
    let search = RequestOptions {
        provider_tools: vec![ProviderTool::WebSearch {
            allowed_domains: vec!["example.org".into()],
            blocked_domains: vec![],
        }],
        ..Default::default()
    };
    let query = send_with_options(&client, &[ModelItem::user("public query")], &search).unwrap();
    let answer = drain(query).1.unwrap();
    assert_eq!(answer.id, "search");
    assert_eq!(answer.text, "OK");
    history.push(ModelItem::Assistant {
        reply: first,
        results: vec![],
    });
    history.push(ModelItem::user("second prompt"));
    assert_eq!(drain(send(&client, &history)).1.unwrap().id, "second");
    assert_eq!(
        drain(send(&client, &[ModelItem::user("new checkpoint")]))
            .1
            .unwrap()
            .id,
        "third"
    );
    server.join().unwrap();
}

#[test]
fn a_retry_after_a_tool_result_uses_full_history_over_http() {
    use syzygy_runtime_contracts::model::{ToolOutput, ToolResult};
    use tiny_http::{Header, Response, Server};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = loopback_client(listener.local_addr().unwrap(), Backend::Codex);
    let server = thread::spawn(move || {
        let mut peer = accept(&listener);
        complete(
            &mut peer,
            "first",
            json!([{"type":"function_call","id":"fc","call_id":"call_one","name":"lookup","arguments":"{}","status":"completed"}]),
        );
        let incremental = read(&mut peer);
        assert_eq!(incremental["previous_response_id"], "first");
        assert_eq!(incremental["input"].as_array().unwrap().len(), 1);
        assert_eq!(incremental["input"][0]["type"], "function_call_output");
        drop(peer);
        let http = Server::from_listener(listener, None).unwrap();
        let mut request = http.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        assert_eq!(request.url(), "/backend-api/codex/responses");
        assert!(
            request
                .headers()
                .iter()
                .any(|h| h.field.equiv("content-encoding") && h.value.as_str() == "zstd")
        );
        let bytes = zstd::stream::decode_all(request.as_reader()).unwrap();
        let full: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(full.get("previous_response_id").is_none());
        assert!(full["input"].to_string().contains("original task"));
        assert_eq!(
            full["input"].as_array().unwrap().last(),
            Some(&incremental["input"][0])
        );
        let event = json!({"type":"response.completed","response":{"id":"retry","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"OK"}]}]}});
        let body = Response::from_string(format!("data: {event}\n\n"))
            .with_header(Header::from_bytes("content-type", "text/event-stream").unwrap());
        request.respond(body).unwrap();
    });
    let mut history = vec![ModelItem::user("original task")];
    let first = drain(send(&client, &history)).1.unwrap();
    assert_eq!(first.calls.len(), 1);
    history.push(ModelItem::Assistant {
        reply: first,
        results: vec![ToolResult {
            call_id: "call_one".into(),
            output: ToolOutput::text("data".repeat(1000)),
        }],
    });
    assert!(drain(send(&client, &history)).1.is_err());
    // Only a new engine attempt may resend the committed result.
    assert_eq!(drain(send(&client, &history)).1.unwrap().id, "retry");
    server.join().unwrap();
}

#[test]
fn disconnect_after_generation_does_not_repeat_the_request() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = loopback_client(listener.local_addr().unwrap(), Backend::Codex);
    let server = thread::spawn(move || drop(accept(&listener)));
    assert!(
        drain(send(&client, &[ModelItem::user("do it once")]))
            .1
            .is_err()
    );
    server.join().unwrap();
    let state = client.native.state.lock().unwrap();
    assert!(state.http_only && state.idle.is_none());
}

#[test]
#[ignore = "loopback only, measures long-context continuation"]
fn perf_probe_codex_continuation() {
    const N: usize = 15;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = loopback_client(listener.local_addr().unwrap(), Backend::Codex);
    let server = thread::spawn(move || {
        let mut peer = accept(&listener);
        for id in 0..=N {
            if id > 0 {
                let frame = read(&mut peer);
                assert_eq!(frame["previous_response_id"], format!("r{}", id - 1));
                assert_eq!(frame["input"].as_array().unwrap().len(), 1);
            }
            complete(
                &mut peer,
                &format!("r{id}"),
                json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"OK"}]}]),
            );
        }
    });
    let mut history: Vec<_> = (0..1000)
        .map(|i| ModelItem::user(format!("sample {i} {}", "x".repeat(512))))
        .collect();
    let mut samples = Vec::new();
    for i in 0..=N {
        let start = Instant::now();
        let reply = drain(send(&client, &history)).1.unwrap();
        if i > 0 {
            samples.push(start.elapsed());
        }
        assert_eq!(reply.text, "OK");
        history.push(ModelItem::Assistant {
            reply,
            results: vec![],
        });
        history.push(ModelItem::user("next"));
    }
    server.join().unwrap();
    samples.sort();
    println!(
        "codex 1000 items, mock warm continuation, median {:?}, worst {:?}",
        samples[N / 2],
        samples[N - 1]
    );
}
