//! Advertise the host's tool schemas to Claude Code via local MCP. Execution
//! belongs to the conversation runtime after it durably admits a reply.

use std::{
    collections::HashMap,
    io::{self, Read},
    sync::Arc,
    thread::{self, JoinHandle},
};

use serde_json::{Map, Value, json};
use syzygy_runtime_contracts::model::{ProviderError, Tool, ToolNamespace};
use tiny_http::{Header, Method, Request, Response, Server};
use uuid::Uuid;

pub(crate) struct Catalog {
    config: Value,
    names: HashMap<String, (String, String)>,
    listener: Option<(Arc<Server>, JoinHandle<()>)>,
}

impl Catalog {
    /// Serve the request's function tools. The request's options were checked
    /// against the provider's capabilities, so there are no other kinds.
    pub(crate) fn new(groups: &[ToolNamespace]) -> Result<Self, ProviderError> {
        let mut schemas = HashMap::new();
        let mut names = HashMap::new();
        for group in groups {
            let mut tools = Vec::new();
            let functions = group.tools.iter().filter_map(|tool| match tool {
                Tool::Function(function) => Some(function),
                Tool::Custom { .. } => None,
            });
            for function in functions {
                let name = native_name(&group.name, &function.name);
                if name.len() > 128 || names.contains_key(&name) {
                    return Err(ProviderError::invalid(
                        "invalid or ambiguous Claude Code tool name",
                    ));
                }
                names.insert(name, (group.name.clone(), function.name.clone()));
                tools.push(json!({
                    "name":function.name, "description":function.description,
                    "inputSchema":function.parameters,
                }));
            }
            schemas.insert(group.name.clone(), tools);
        }

        let mut servers = Map::new();
        let listener = if schemas.is_empty() {
            None
        } else {
            let server = Server::http("127.0.0.1:0").map_err(|error| {
                ProviderError::transient(format!("Claude Code tool catalogue: {error}"))
            })?;
            let server = Arc::new(server);
            let prefix = format!("/{}/", Uuid::new_v4());
            for namespace in schemas.keys() {
                let url = format!("http://{}{prefix}{namespace}", server.server_addr());
                servers.insert(namespace.clone(), json!({"type":"http","url":url}));
            }
            let incoming = Arc::clone(&server);
            let worker = thread::Builder::new()
                .name("claude-tool-catalog".into())
                .spawn(move || {
                    for request in incoming.incoming_requests() {
                        let tools = request
                            .url()
                            .strip_prefix(&prefix)
                            .and_then(|path| schemas.get(path));
                        let _ = serve(request, tools);
                    }
                })
                .map_err(crate::local)?;
            Some((server, worker))
        };

        Ok(Self {
            config: json!({"mcpServers":servers}),
            names,
            listener,
        })
    }

    pub(crate) fn config(&self) -> Value {
        self.config.clone()
    }

    pub(crate) fn lookup(&self, name: &str) -> Option<(&str, &str)> {
        self.names
            .get(name)
            .map(|(namespace, tool)| (namespace.as_str(), tool.as_str()))
    }
}

/// The name Claude Code gives a tool served by the local MCP catalogue.
pub(crate) fn native_name(namespace: &str, name: &str) -> String {
    format!("mcp__{namespace}__{name}")
}

impl Drop for Catalog {
    fn drop(&mut self) {
        if let Some((server, worker)) = self.listener.take() {
            server.unblock();
            let _ = worker.join();
        }
    }
}

fn serve(mut request: Request, tools: Option<&Vec<Value>>) -> io::Result<()> {
    // The only client is a native subprocess. It never needs a browser origin.
    if request.headers().iter().any(|h| h.field.equiv("Origin")) {
        return request.respond(Response::empty(403));
    }
    let Some(tools) = tools else {
        return request.respond(Response::empty(404));
    };
    if request.method() != &Method::Post {
        return request.respond(Response::empty(405));
    }
    const MAX_RPC: usize = 1024 * 1024;
    if request.body_length().is_some_and(|length| length > MAX_RPC) {
        return request.respond(Response::empty(413));
    }
    let mut body = Vec::new();
    request
        .as_reader()
        .take(MAX_RPC as u64 + 1)
        .read_to_end(&mut body)?;
    if body.len() > MAX_RPC {
        return request.respond(Response::empty(413));
    }
    let Ok(rpc) = serde_json::from_slice::<Value>(&body) else {
        return request.respond(Response::empty(400));
    };
    let Some(method) = rpc["method"].as_str().filter(|_| rpc["jsonrpc"] == "2.0") else {
        return request.respond(Response::empty(400));
    };
    let Some(id) = rpc.get("id") else {
        return request.respond(Response::empty(202));
    };

    let result = match method {
        "initialize" => {
            let version = rpc["params"]["protocolVersion"]
                .as_str()
                .filter(|v| matches!(*v, "2025-03-26" | "2025-06-18"))
                .unwrap_or("2025-11-25");
            json!({"protocolVersion":version,"capabilities":{"tools":{}},
                   "serverInfo":{"name":"Syzygy","version":env!("CARGO_PKG_VERSION")}})
        }
        "tools/list" => json!({"tools":tools}),
        "ping" => json!({}),
        "tools/call" => json!({"isError":true,"content":[{"type":"text",
            "text":"Tool execution is handled by the Syzygy conversation runtime."}]}),
        _ => {
            return reply(
                request,
                json!({"jsonrpc":"2.0","id":id,
            "error":{"code":-32601,"message":"Method not found"}}),
            );
        }
    };
    reply(request, json!({"jsonrpc":"2.0","id":id,"result":result}))
}

fn reply(request: Request, payload: Value) -> io::Result<()> {
    request.respond(Response::from_string(payload.to_string()).with_header(
        Header::from_bytes("Content-Type", "application/json").expect("static HTTP header"),
    ))
}

#[cfg(test)]
#[path = "../tests/unit/catalog.rs"]
mod tests;
