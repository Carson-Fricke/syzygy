//! Shared MCP tools and resources over stdio and Streamable HTTP. Only the operator's host config
//! supplies executable paths. No server is started during discovery.
use crate::{Approve, Workspace, process};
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

#[derive(serde::Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
struct Server {
    #[serde(default)]
    disabled: bool,
    command: Option<PathBuf>,
    url: Option<String>,
    bearer_token_env: Option<String>,
    allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    args: Vec<String>,
}
type Servers = BTreeMap<String, Server>;

/// Validate an operator edit without opening a connection. Return the same
/// redacted destination that an approval would show.
pub fn validate_server(value: &Value) -> Result<String, String> {
    let server: Server = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
    server.endpoint()
}

fn configured(data: &[u8]) -> Result<Servers, String> {
    let mut servers: Servers =
        serde_json::from_slice(data).map_err(|e| format!("invalid MCP configuration: {e}"))?;
    servers.retain(|_, server| !server.disabled);
    Ok(servers)
}

#[test]
fn disabled_servers_are_excluded_from_discovery_and_direct_dispatch() {
    let servers = configured(br#"{"on":{"url":"https://example.org/mcp"},"off":{"disabled":true,"url":"https://example.org/mcp"}}"#).unwrap();
    assert_eq!(servers.keys().collect::<Vec<_>>(), ["on"]);
    assert!(validate_server(&json!({"command":"relative"})).is_err());
    assert_eq!(
        validate_server(&json!({"url":"https://example.org/mcp?secret=hidden"})).unwrap(),
        "https://example.org/mcp"
    );
}

#[derive(Clone, Copy, Debug)]
pub enum Method {
    Resources,
    Templates,
    Read,
    Tools,
    Call,
}

mod sessions;
use sessions::Key;
pub use sessions::Sessions;

impl Sessions {
    pub fn call(
        &self,
        conversation: &str,
        config: Option<&Path>,
        ws: &Workspace,
        approve: &dyn Approve,
        operation: Method,
        args: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError> {
        let servers: Servers = match config.map(std::fs::read).transpose() {
            Ok(Some(data)) => configured(&data)?,
            Ok(None) => Servers::new(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Servers::new(),
            Err(e) => return Err(e.to_string().into()),
        };
        let (method, key) = match operation {
            Method::Resources => ("resources/list", "resources"),
            Method::Templates => ("resources/templates/list", "resourceTemplates"),
            Method::Read => ("resources/read", "contents"),
            Method::Tools => ("tools/list", "tools"),
            Method::Call => ("tools/call", "content"),
        };
        let mut params = args.clone();
        let target = params
            .remove("server")
            .map(|s| {
                s.as_str()
                    .map(str::to_owned)
                    .ok_or("Expected a server name")
            })
            .transpose()?;
        let valid = match method {
            "tools/call" => {
                params.len() == 2 && params.contains_key("name") && params.contains_key("arguments")
            }
            "resources/read" => {
                params.len() == 1 && params.get("uri").is_some_and(Value::is_string)
            }
            _ => {
                params.is_empty()
                    || (params.len() == 1 && params.get("cursor").is_some_and(Value::is_string))
            }
        };
        if !valid {
            return Err("invalid MCP parameters".into());
        }
        if target.is_none()
            && (params.contains_key("cursor") || matches!(key, "contents" | "content"))
        {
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
            if method == "tools/call" {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("Expected a tool name")?;
                if !definition.permits(name) {
                    return Err("MCP tool is not allowed".into());
                }
                if !params.get("arguments").is_some_and(Value::is_object) {
                    return Err("Expected MCP arguments".into());
                }
            }
            let endpoint = definition.endpoint()?;
            let description = format!(
                "MCP {server} {method} {}\n{endpoint}",
                Value::Object(params.clone())
            );
            if !crate::approve::command(approve, ws.root(), &description)
                .map_err(|e| e.to_string())?
            {
                return Err("MCP request denied".into());
            }
            let params = Value::Object(params.clone());
            let session_key = Key {
                root: ws.root().to_owned(),
                conversation: conversation.to_owned(),
                server: server.clone(),
                definition: definition.clone(),
            };
            let result = self.invoke(session_key, method, params)?;

            if method == "tools/call" {
                if !result["content"].is_array() {
                    return Err("invalid MCP tool result".into());
                }
                if result["isError"] == true {
                    return Err(format!("MCP tool failed: {}", result["content"]).into());
                }
                return Ok(ToolOutcome::ok(result.to_string())
                    .with_result(Map::from_iter([("result".into(), result)])));
            }
            if let Some(next) = result.get("nextCursor").and_then(Value::as_str) {
                cursors.insert(server.clone(), next.into());
            }
            for row in result[key].as_array().ok_or("invalid resource response")? {
                if key == "tools" && !row["name"].as_str().is_some_and(|n| definition.permits(n)) {
                    continue;
                }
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
        Ok(ToolOutcome::ok(Value::Object(out.clone()).to_string()).with_result(out))
    }
}

/// Keep one reader across requests so a buffered notification is not lost.
fn stdio_rpc(input: &mut impl Write, output: &mut impl BufRead, v: Value) -> Result<Value, String> {
    writeln!(input, "{v}")
        .and_then(|_| input.flush())
        .map_err(|e| e.to_string())?;
    let Some(id) = v.get("id") else {
        return Ok(Value::Null);
    };
    for line in output.take(4 * 1024 * 1024).lines() {
        let value: Value =
            serde_json::from_str(&line.map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        if let Some(reply) = response(value, id)? {
            return Ok(reply);
        }
    }
    Err("MCP server closed the stream or exceeded 4 MiB".into())
}

#[cfg(test)]
fn exchange(
    mut input: impl Write,
    output: impl Read,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let mut output = BufReader::new(output);
    Protocol::default().call(method, params, |v| stdio_rpc(&mut input, &mut output, v))
}

fn response(value: Value, id: &Value) -> Result<Option<Value>, String> {
    if value["id"] != *id || value["jsonrpc"] != "2.0" || value.get("method").is_some() {
        return Ok(None);
    }
    if let Some(error) = value.get("error") {
        return Err(format!("MCP error: {error}"));
    }
    value
        .get("result")
        .cloned()
        .map(Some)
        .ok_or_else(|| "invalid MCP response".into())
}
/// Each initialized session owns one sequence of JSON-RPC request IDs.
#[derive(Default)]
struct Protocol {
    capabilities: Option<Value>,
    id: u64,
}

impl Protocol {
    fn call(
        &mut self,
        method: &str,
        params: Value,
        mut rpc: impl FnMut(Value) -> Result<Value, String>,
    ) -> Result<Value, String> {
        if self.capabilities.is_none() {
            let init = rpc(
                json!({"jsonrpc":"2.0","method":"initialize","id":1,"params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"Syzygy","version":env!("CARGO_PKG_VERSION")}}}),
            )?;
            if !matches!(
                init["protocolVersion"].as_str(),
                Some("2025-11-25" | "2025-06-18" | "2025-03-26" | "2024-11-05")
            ) {
                return Err("server did not negotiate a supported MCP version".into());
            }
            rpc(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
            self.capabilities = Some(init["capabilities"].clone());
            self.id = 1;
        }
        let capability = if method.starts_with("tools/") {
            "tools"
        } else {
            "resources"
        };
        if self
            .capabilities
            .as_ref()
            .is_none_or(|caps| caps[capability].is_null())
        {
            return Err(format!("server did not negotiate MCP {capability}"));
        }
        self.id += 1;
        rpc(json!({"jsonrpc":"2.0","method":method,"id":self.id,"params":params}))
    }
}

impl Server {
    fn permits(&self, name: &str) -> bool {
        self.allowed_tools
            .as_ref()
            .is_none_or(|list| list.iter().any(|item| item == name))
    }
    fn endpoint(&self) -> Result<String, String> {
        match (&self.command, &self.url) {
            (Some(path), None) if path.is_absolute() && self.bearer_token_env.is_none() => {
                Ok(path.display().to_string())
            }
            (None, Some(url)) if self.args.is_empty() => {
                let url = reqwest::Url::parse(url).map_err(|_| "invalid MCP URL")?;
                let local = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
                if !(url.scheme() == "https" || (url.scheme() == "http" && local))
                    || url.password().is_some()
                    || !url.username().is_empty()
                    || url.fragment().is_some()
                {
                    return Err("MCP requires HTTPS or loopback HTTP".into());
                }
                Ok(format!(
                    "{}{}",
                    url.origin().ascii_serialization(),
                    url.path()
                ))
            }
            _ => Err("Configure one absolute MCP command or HTTPS URL".into()),
        }
    }
}
fn http_response(input: impl Read, sse: bool, id: &Value) -> Result<Value, String> {
    let mut reader = BufReader::new(input.take(4 * 1024 * 1024 + 1));
    let parse = |s: &str| response(serde_json::from_str(s).map_err(|_| "invalid MCP JSON")?, id);
    if sse {
        let mut event = String::new();
        for line in reader.lines() {
            let line = line.map_err(|_| "MCP stream failed")?;
            if let Some(data) = line.strip_prefix("data:") {
                event.push_str(data);
                event.push('\n');
            }
            if line.is_empty() && !event.is_empty() {
                if let Some(v) = parse(&event)? {
                    return Ok(v);
                }
                event.clear();
            }
        }
    } else {
        let mut data = String::new();
        reader
            .read_to_string(&mut data)
            .map_err(|_| "MCP response failed")?;
        if data.len() <= 4 * 1024 * 1024
            && let Some(value) = parse(&data)?
        {
            return Ok(value);
        }
    }
    Err("missing MCP response or exceeded 4 MiB".into())
}

#[cfg(test)]
#[path = "tests/unit/mcp.rs"]
mod tests;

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
