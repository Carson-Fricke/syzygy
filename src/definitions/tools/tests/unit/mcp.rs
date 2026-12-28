use super::*;
use crate::Approval;
use tiny_http::{Header, Response};

#[test]
fn stdio_negotiates_tools_and_keeps_correlated_results() {
    let replies = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{\"tools\":{}}}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}\n"
    );
    let mut sent = vec![];
    let arguments = json!({"name":"echo","arguments":{"message":"one"}});
    let result = exchange(
        &mut sent,
        replies.as_bytes(),
        "tools/call",
        arguments.clone(),
    )
    .unwrap();
    assert_eq!(result["content"][0]["text"], "ok");
    let data = String::from_utf8(sent).unwrap();
    let request: Value = serde_json::from_str(data.lines().last().unwrap()).unwrap();
    assert_eq!(request["method"], "tools/call");
    assert_eq!(request["params"], arguments);
    assert!(exchange(vec![], replies.as_bytes(), "resources/list", json!({})).is_err());
}

#[test]
fn streamable_http_uses_negotiated_session_approval_and_allowlist() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", server.server_addr());
    let path = dir.path().join("mcp.json");
    std::fs::write(
        &path,
        json!({"sample":{"url":url,"allowed_tools":["echo"]}}).to_string(),
    )
    .unwrap();
    let sessions = Sessions::default();
    let invoke = |chat: &str, name: &str, approve: &dyn Approve| {
        sessions.call(
            chat,
            Some(&path),
            &workspace,
            approve,
            "call_mcp_tool",
            json!({"server":"sample","name":name,"arguments":{"message":"one"}})
                .as_object()
                .unwrap(),
        )
    };
    let yes = |_: Approval<'_>| Ok(true);
    assert!(
        invoke("parent", "write", &yes)
            .unwrap_err()
            .message
            .contains("allowed")
    );
    assert!(
        invoke("parent", "echo", &|_: Approval<'_>| Ok(false))
            .unwrap_err()
            .message
            .contains("denied")
    );
    let handle = std::thread::spawn(move || {
        let mut calls = [2, 3, 2, 2].into_iter();
        for method in [
            "initialize",
            "notifications/initialized",
            "tools/call",
            "tools/call",
            "initialize",
            "notifications/initialized",
            "tools/call",
            "DELETE",
            "initialize",
            "notifications/initialized",
            "tools/call",
            "DELETE",
            "DELETE",
        ] {
            let mut req = server
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            assert_eq!(req.url(), "/mcp");
            if method != "initialize" {
                for (name, value) in [
                    ("mcp-session-id", "test-session"),
                    ("mcp-protocol-version", "2025-06-18"),
                ] {
                    assert!(
                        req.headers()
                            .iter()
                            .any(|h| h.field.equiv(name) && h.value.as_str() == value)
                    );
                }
            }
            if method == "DELETE" {
                assert_eq!(req.method(), &tiny_http::Method::Delete);
                req.respond(Response::empty(204)).unwrap();
                continue;
            }
            let v: Value = serde_json::from_reader(req.as_reader()).unwrap();
            assert_eq!(v["method"], method);
            match method {
                "initialize" => {
                    let init = json!({"jsonrpc":"2.0","id":1,"result":{
                        "protocolVersion":"2025-06-18","capabilities":{"tools":{}}
                    }});
                    let session = Header::from_bytes("mcp-session-id", "test-session").unwrap();
                    req.respond(Response::from_string(init.to_string()).with_header(session))
                        .unwrap();
                }
                "tools/call" => {
                    assert_eq!(
                        v["params"],
                        json!({"name":"echo","arguments":{"message":"one"}})
                    );
                    let id = calls.next().unwrap();
                    assert_eq!(v["id"], id);
                    let body = concat!(
                        "data: {\"jsonrpc\":\"2.0\",\"id\":9,\"result\":{}}\n\n",
                        "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}\n\n"
                    ).replace("\"id\":2",&format!("\"id\":{id}"));
                    let sse = Header::from_bytes("Content-Type", "text/event-stream").unwrap();
                    req.respond(Response::from_string(body).with_header(sse))
                        .unwrap()
                }
                _ => req.respond(Response::empty(202)).unwrap(),
            }
        }
    });
    assert!(invoke("parent", "echo", &yes).unwrap().text.contains("ok"));
    assert!(
        invoke("parent", "echo", &|_: Approval<'_>| Ok(false))
            .unwrap_err()
            .message
            .contains("denied")
    );
    assert!(invoke("parent", "echo", &yes).unwrap().text.contains("ok"));
    assert!(invoke("child", "echo", &yes).unwrap().text.contains("ok"));
    // A changed allowlist invalidates the cached transport even when this
    // particular request is still permitted.
    std::fs::write(
        &path,
        json!({"sample":{"url":url,"allowed_tools":["echo","new"]}}).to_string(),
    )
    .unwrap();
    assert!(invoke("parent", "echo", &yes).unwrap().text.contains("ok"));
    drop(sessions);
    handle.join().unwrap();
}

#[test]
#[ignore = "mock loopback MCP session performance probe"]
fn perf_probe_mcp_sessions() {
    const CALLS: usize = 16;
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let path = dir.path().join("mcp.json");
    let url = format!("http://{}/mcp", server.server_addr());
    std::fs::write(&path, json!({"sample":{"url":url}}).to_string()).unwrap();
    let handle = std::thread::spawn(move || {
        let (mut calls, mut starts) = (0, 0);
        loop {
            let mut req = server
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            if req.method() == &tiny_http::Method::Delete {
                req.respond(Response::empty(204)).unwrap();
                if calls == CALLS {
                    return starts;
                }
                continue;
            }
            let request: Value = serde_json::from_reader(req.as_reader()).unwrap();
            let result = match request["method"].as_str().unwrap() {
                "initialize" => {
                    starts += 1;
                    json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}})
                }
                "notifications/initialized" => {
                    req.respond(Response::empty(202)).unwrap();
                    continue;
                }
                "tools/list" => {
                    calls += 1;
                    json!({"tools":[]})
                }
                other => panic!("unexpected method {other}"),
            };
            let response = json!({"jsonrpc":"2.0","id":request["id"],"result":result});
            req.respond(
                Response::from_string(response.to_string())
                    .with_header(Header::from_bytes("mcp-session-id", "mock-session").unwrap()),
            )
            .unwrap();
        }
    });
    let yes = |_: Approval<'_>| Ok(true);
    let args = Map::new();
    let start = std::time::Instant::now();
    let sessions = Sessions::default();
    for _ in 0..CALLS {
        sessions
            .call(
                "chat",
                Some(&path),
                &workspace,
                &yes,
                "list_mcp_tools",
                &args,
            )
            .unwrap();
    }
    drop(sessions);
    let starts = handle.join().unwrap();
    println!(
        "MCP mock loopback {CALLS} requests {starts} initializations total {:?}",
        start.elapsed()
    );
}

#[test]
fn a_restarted_server_gets_a_new_session_and_runs_each_call_once() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(dir.path()).unwrap();
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let path = dir.path().join("mcp.json");
    let url = format!("http://{}/mcp", server.server_addr());
    std::fs::write(&path, json!({"sample":{"url":url}}).to_string()).unwrap();
    // The first session ends after one call. The last call finds no server
    // that will keep a session, which must not be retried without end.
    let handle = std::thread::spawn(move || {
        let (mut started, mut ran, mut live) = (0, 0, String::new());
        while let Some(mut req) = server.recv_timeout(Duration::from_secs(5)).unwrap() {
            assert_ne!(req.method(), &tiny_http::Method::Delete);
            let named = req
                .headers()
                .iter()
                .find(|h| h.field.equiv("mcp-session-id"));
            let named = named.map(|h| h.value.to_string());
            let v: Value = serde_json::from_reader(req.as_reader()).unwrap();
            if v["method"] == "initialize" {
                assert_eq!(named, None);
                started += 1;
                live = format!("s{started}");
            } else if named.as_ref() != Some(&live) {
                req.respond(Response::empty(404)).unwrap();
                if started == 3 {
                    return (started, ran);
                }
                continue;
            }
            let result = match v["method"].as_str().unwrap() {
                "initialize" => {
                    json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}})
                }
                "notifications/initialized" => {
                    req.respond(Response::empty(202)).unwrap();
                    if started == 3 {
                        live.clear();
                    }
                    continue;
                }
                _ => {
                    ran += 1;
                    live.clear();
                    json!({"content":[{"type":"text","text":"ok"}]})
                }
            };
            let body = json!({"jsonrpc":"2.0","id":v["id"],"result":result}).to_string();
            let session = Header::from_bytes("mcp-session-id", format!("s{started}")).unwrap();
            req.respond(Response::from_string(body).with_header(session))
                .unwrap();
        }
        panic!("the last call was never refused");
    });
    let sessions = Sessions::default();
    let args = json!({"server":"sample","name":"echo","arguments":{}});
    let call = || {
        sessions.call(
            "chat",
            Some(&path),
            &workspace,
            &|_: Approval<'_>| Ok(true),
            "call_mcp_tool",
            args.as_object().unwrap(),
        )
    };
    assert!(call().unwrap().text.contains("ok"));
    assert!(call().unwrap().text.contains("ok"));
    assert!(call().unwrap_err().message.contains("404"));
    assert_eq!(handle.join().unwrap(), (3, 2));
}
