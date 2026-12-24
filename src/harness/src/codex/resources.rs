//! The resource subset of MCP over stdio. Only the operator's host config
//! supplies executable paths. No server is started during discovery.
use crate::{Approval, Approve, Workspace, process};
use runtime::engine::{ToolError, ToolOutcome};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::mpsc,
    time::Duration,
};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Server {
    command: PathBuf,
    #[serde(default)]
    args: Vec<String>,
}
type Servers = BTreeMap<String, Server>;

pub fn specs() -> Vec<Value> {
    use super::tools::spec;
    let list = |name: &str, description: &str| {
        spec(
            name,
            description,
            json!({
                "server": {"type":"string","description":"MCP server name."},
                "cursor": {"type":"string","description":format!("Opaque cursor from a previous {name} call.")}
            }),
            &[],
        )
    };
    vec![
        list(
            "list_mcp_resources",
            "Lists resources provided by MCP servers.",
        ),
        list(
            "list_mcp_resource_templates",
            "Lists resource templates provided by MCP servers.",
        ),
        spec(
            "read_mcp_resource",
            "Read a specific resource from an MCP server given the server name and resource URI.",
            json!({
                "server":{"type":"string","description":"MCP server name."},
                "uri":{"type":"string","description":"Resource URI to read."}
            }),
            &["server", "uri"],
        ),
    ]
}

pub fn call(
    config: Option<&Path>,
    ws: &Workspace,
    approve: &dyn Approve,
    name: &str,
    args: &Map<String, Value>,
) -> Result<ToolOutcome, ToolError> {
    let servers: Servers = match config.map(std::fs::read).transpose() {
        Ok(Some(data)) => {
            serde_json::from_slice(&data).map_err(|e| format!("invalid MCP configuration: {e}"))?
        }
        Ok(None) => Servers::new(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Servers::new(),
        Err(e) => return Err(e.to_string().into()),
    };
    let (method, key) = match name {
        "list_mcp_resources" => ("resources/list", "resources"),
        "list_mcp_resource_templates" => ("resources/templates/list", "resourceTemplates"),
        "read_mcp_resource" => ("resources/read", "contents"),
        _ => return Err("unknown resource method".into()),
    };
    let mut params = args.clone();
    let target = params
        .remove("server")
        .and_then(|s| s.as_str().map(str::to_owned));
    if target.is_none() && (params.contains_key("cursor") || key == "contents") {
        return Err("specify a server".into());
    }
    if target.as_ref().is_some_and(|s| !servers.contains_key(s)) {
        return Err("unknown MCP server".into());
    }
    let mut rows = vec![];
    let mut cursors = Map::new();
    for (server, definition) in servers {
        if target.as_ref().is_some_and(|s| s != &server) {
            continue;
        }
        if !definition.command.is_absolute() {
            return Err("MCP command must be an absolute path".into());
        }
        let mut argv = vec![definition.command.display().to_string()];
        argv.extend(definition.args);
        let description = format!(
            "MCP {server} {method} {}\n{}",
            Value::Object(params.clone()),
            json!(argv)
        );
        if !approve
            .approve(Approval::Command {
                directory: ws.root(),
                command: &description,
            })
            .map_err(|e| e.to_string())?
        {
            return Err("MCP request denied".into());
        }
        let result = query(ws, &argv, method, Value::Object(params.clone()))?;
        if let Some(next) = result.get("nextCursor").and_then(Value::as_str) {
            cursors.insert(server.clone(), next.into());
        }
        for row in result[key].as_array().ok_or("invalid resource response")? {
            let mut row = row.as_object().cloned().ok_or("invalid resource item")?;
            row.insert("server".into(), server.clone().into());
            rows.push(Value::Object(row));
        }
    }
    let mut out = Map::from_iter([(key.to_string(), Value::Array(rows))]);
    if let Some(target) = target {
        if let Some(cursor) = cursors.remove(&target) {
            out.insert("nextCursor".into(), cursor);
        }
    } else if !cursors.is_empty() {
        out.insert("nextCursors".into(), cursors.into());
    }
    Ok(ToolOutcome::ok("").with_result(out))
}

fn query(ws: &Workspace, argv: &[String], method: &str, params: Value) -> Result<Value, String> {
    let mut child = process::command(argv, ws.root())
        .and_then(|mut c| {
            c.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
        })
        .map_err(|e| e.to_string())?;
    let stdin = child.stdin.take().ok_or("no server stdin")?;
    let stdout = child.stdout.take().ok_or("no server stdout")?;
    let method = method.to_owned();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(exchange(stdin, stdout, &method, params));
    });
    let result = rx.recv_timeout(Duration::from_secs(15));
    if !matches!(child.try_wait(), Ok(Some(_))) {
        process::stop(&mut child);
    }
    let _ = child.wait();
    result.map_err(|_| "MCP resource request timed out".to_owned())?
}

fn exchange(
    mut input: impl Write,
    output: impl Read,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let mut lines = BufReader::new(output.take(4 * 1024 * 1024)).lines();
    let mut send = |v: Value| {
        writeln!(input, "{v}")
            .and_then(|_| input.flush())
            .map_err(|e| e.to_string())
    };
    let mut response = |id: u32| -> Result<Value, String> {
        for line in lines.by_ref() {
            let value: Value = serde_json::from_str(&line.map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
            if value["id"] != id || value["jsonrpc"] != "2.0" || value.get("method").is_some() {
                continue;
            }
            if let Some(error) = value.get("error") {
                return Err(format!("MCP error: {error}"));
            }
            return value
                .get("result")
                .cloned()
                .ok_or_else(|| "invalid MCP response".into());
        }
        Err("MCP server closed the stream or exceeded 4 MiB".into())
    };
    send(
        json!({"jsonrpc":"2.0","method":"initialize","id":1,"params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"Syzygy","version":env!("CARGO_PKG_VERSION")}}}),
    )?;
    let init = response(1)?;
    if !matches!(
        init["protocolVersion"].as_str(),
        Some("2025-11-25" | "2025-06-18" | "2025-03-26" | "2024-11-05")
    ) || init["capabilities"]["resources"].is_null()
    {
        return Err("server did not negotiate MCP resources".into());
    }
    send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
    send(json!({"jsonrpc":"2.0","method":method,"id":2,"params":params}))?;
    response(2)
}

#[test]
fn initialize_then_list() {
    let mut sent = vec![];
    let replies = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{\"resources\":{}}}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/resources/list_changed\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"resources\":[{\"uri\":\"test:notes\"}]}}\n"
    );
    let response = exchange(
        &mut sent,
        replies.as_bytes(),
        "resources/list",
        json!({"cursor":"next"}),
    )
    .unwrap();
    assert_eq!(response["resources"][0]["uri"], "test:notes");
    let messages = String::from_utf8(sent)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str::<Value>(s).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(messages[1]["method"], "notifications/initialized");
    assert_eq!(messages[2]["params"]["cursor"], "next");
}
