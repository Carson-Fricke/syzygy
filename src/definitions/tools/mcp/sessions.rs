//! A run owns the pool. Check out one connection per request, and only
//! return it once its correlated response has arrived. Never automatically
//! replay an ambiguous failure, especially for tools with side effects.
use super::*;
use crate::idle::Idle;
use reqwest::{blocking::Client, header, redirect};
use std::{process::Child, sync::Arc, time::Instant};

const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub struct Sessions {
    idle: Arc<Idle<Session>>,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            idle: Idle::new(8, Duration::from_secs(60)),
        }
    }
}

pub(super) struct Key {
    pub(super) root: PathBuf,
    pub(super) conversation: String,
    pub(super) server: String,
    pub(super) definition: Server,
}

struct Session {
    key: Key,
    protocol: Protocol,
    transport: Transport,
}

impl Sessions {
    pub(super) fn invoke(&self, key: Key, method: &str, params: Value) -> Result<Value, String> {
        let auth = key
            .definition
            .bearer_token_env
            .as_deref()
            .map(bearer)
            .transpose()?;
        // A new config, a rotated token or a closed pipe invalidates the old
        // session. Neither the protocol nor the process is shared across agents.
        let mut existing = self.idle.take(|s| {
            s.key.root == key.root
                && s.key.conversation == key.conversation
                && s.key.server == key.server
        });
        if existing.as_mut().is_some_and(|s| {
            s.key.definition != key.definition || !s.transport.usable(auth.as_ref())
        }) {
            existing = None;
        }
        let mut session = match existing {
            Some(s) => s,
            _ => Session {
                transport: Transport::open(&key, auth)?,
                key,
                protocol: Protocol::default(),
            },
        };
        let deadline = Instant::now() + TIMEOUT;
        let result = session.protocol.call(method, params, |request| {
            session.transport.rpc(request, deadline)
        })?;
        self.idle.put(session);
        Ok(result)
    }
}

fn bearer(key: &str) -> Result<header::HeaderValue, String> {
    let token = std::env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or("missing MCP bearer token")?;
    let mut auth = header::HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| "invalid MCP bearer token")?;
    auth.set_sensitive(true);
    Ok(auth)
}

enum Transport {
    Http(Http),
    Process(Process),
}

impl Transport {
    fn open(key: &Key, auth: Option<header::HeaderValue>) -> Result<Self, String> {
        if let Some(cmd) = &key.definition.command {
            let mut argv = vec![cmd.display().to_string()];
            argv.extend(key.definition.args.clone());
            return Process::start(&key.root, &argv).map(Self::Process);
        }
        let url = reqwest::Url::parse(key.definition.url.as_deref().ok_or("missing MCP URL")?)
            .map_err(|_| "invalid MCP URL")?;
        syzygy_provider_http::check_destination(&url).map_err(|e| e.to_string())?;
        let mut headers = header::HeaderMap::new();
        if let Some(auth) = auth {
            headers.insert(header::AUTHORIZATION, auth);
        }
        let client = Client::builder()
            .redirect(redirect::Policy::none())
            .timeout(TIMEOUT)
            .build()
            .map_err(|_| "failed to build MCP client")?;
        Ok(Self::Http(Http {
            client,
            url,
            headers,
        }))
    }

    fn usable(&mut self, auth: Option<&header::HeaderValue>) -> bool {
        match self {
            Self::Process(s) => matches!(s.child.try_wait(), Ok(None)),
            Self::Http(s) => s.headers.get(header::AUTHORIZATION) == auth,
        }
    }

    fn rpc(&mut self, request: Value, deadline: Instant) -> Result<Value, String> {
        match self {
            Self::Process(s) => s.rpc(request, deadline),
            Self::Http(s) => s.rpc(request),
        }
    }
}

type Request = (Value, mpsc::Sender<Result<Value, String>>);
struct Process {
    child: Child,
    requests: mpsc::Sender<Request>,
}
impl Process {
    fn start(root: &Path, argv: &[String]) -> Result<Self, String> {
        let mut child = process::command(argv, root)
            .and_then(|mut c| {
                c.stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
            })
            .map_err(|e| e.to_string())?;
        let mut input = child.stdin.take().expect("piped MCP stdin");
        let mut output = BufReader::new(child.stdout.take().expect("piped MCP stdout"));
        let (requests, incoming) = mpsc::channel::<Request>();
        let session = Self { child, requests };
        std::thread::Builder::new()
            .name("mcp-stdio".into())
            .spawn(move || {
                for (request, reply) in incoming {
                    let result = stdio_rpc(&mut input, &mut output, request);
                    if reply.send(result).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(session)
    }
    fn rpc(&self, request: Value, deadline: Instant) -> Result<Value, String> {
        let (tx, rx) = mpsc::channel();
        self.requests
            .send((request, tx))
            .map_err(|_| "MCP server closed the stream")?;
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| "MCP request timed out")?
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            process::stop(&mut self.child);
        }
        let _ = self.child.wait();
    }
}

struct Http {
    client: Client,
    url: reqwest::Url,
    headers: header::HeaderMap,
}
impl Http {
    fn rpc(&mut self, request: Value) -> Result<Value, String> {
        let reply = self
            .client
            .post(self.url.clone())
            .headers(self.headers.clone())
            .header(header::ACCEPT, "application/json, text/event-stream")
            .json(&request)
            .send()
            .map_err(|_| "MCP transport failed")?;
        if !reply.status().is_success() {
            return Err(format!("MCP HTTP {}", reply.status()));
        }
        let Some(id) = request.get("id") else {
            return Ok(Value::Null);
        };
        if id == 1
            && let Some(session) = reply.headers().get("mcp-session-id")
        {
            let mut session = session.clone();
            session.set_sensitive(true);
            self.headers.insert("mcp-session-id", session);
        }
        let sse = reply
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .is_some_and(|s| s.starts_with("text/event-stream"));
        let result = http_response(reply, sse, id)?;
        if id == 1 {
            let version = result["protocolVersion"]
                .as_str()
                .ok_or("missing MCP version")?;
            self.headers.insert(
                "mcp-protocol-version",
                header::HeaderValue::from_str(version).map_err(|_| "bad MCP version")?,
            );
        }
        Ok(result)
    }
}
impl Drop for Http {
    fn drop(&mut self) {
        if self.headers.contains_key("mcp-session-id") {
            let _ = self
                .client
                .delete(self.url.clone())
                .headers(std::mem::take(&mut self.headers))
                .timeout(Duration::from_millis(500))
                .send();
        }
    }
}
