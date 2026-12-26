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
    let invoke = |name: &str, approve: &dyn Approve| {
        call(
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
        invoke("write", &yes)
            .unwrap_err()
            .message
            .contains("allowed")
    );
    assert!(
        invoke("echo", &|_: Approval<'_>| Ok(false))
            .unwrap_err()
            .message
            .contains("denied")
    );
    let handle = std::thread::spawn(move || {
        for method in [
            "initialize",
            "notifications/initialized",
            "tools/call",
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
                    let body = concat!(
                        "data: {\"jsonrpc\":\"2.0\",\"id\":9,\"result\":{}}\n\n",
                        "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}\n\n"
                    );
                    let sse = Header::from_bytes("Content-Type", "text/event-stream").unwrap();
                    req.respond(Response::from_string(body).with_header(sse))
                        .unwrap()
                }
                _ => req.respond(Response::empty(202)).unwrap(),
            }
        }
    });
    let result = invoke("echo", &yes).unwrap();
    assert!(result.text.contains("ok"));
    handle.join().unwrap();
}
