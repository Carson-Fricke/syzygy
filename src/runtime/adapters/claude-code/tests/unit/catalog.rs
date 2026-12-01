//! The loopback MCP catalogue advertises schemas and never executes a tool.

use super::*;
use std::{io::Write, net::TcpStream, time::Duration};
use syzygy_runtime_contracts::model::FunctionTool;

#[test]
fn tool_endpoint_advertises_schema_and_rejects_execution() {
    let schema = json!({"type":"object","properties":{"id":{"type":"string"}}});
    let catalog = Catalog::new(&[ToolNamespace {
        name: "research".into(),
        description: String::new(),
        tools: vec![Tool::Function(FunctionTool {
            name: "lookup".into(),
            description: "Find a record".into(),
            parameters: schema.clone(),
            strict: false,
        })],
    }])
    .unwrap();
    assert_eq!(
        catalog.lookup("mcp__research__lookup"),
        Some(("research", "lookup"))
    );
    assert!(catalog.lookup("Bash").is_none());
    let config = catalog.config();
    let (address, path) = config["mcpServers"]["research"]["url"]
        .as_str()
        .unwrap()
        .strip_prefix("http://")
        .unwrap()
        .split_once('/')
        .unwrap();
    let rpc = |method, params: Value| {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}).to_string();
        write!(stream, "POST /{path} HTTP/1.0\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let listed = rpc("tools/list", json!({}));
    assert_eq!(listed["result"]["tools"][0]["inputSchema"], schema);
    let called = rpc(
        "tools/call",
        json!({"name":"lookup","arguments":{"id":"test"}}),
    );
    assert_eq!(called["result"]["isError"], true);
}
