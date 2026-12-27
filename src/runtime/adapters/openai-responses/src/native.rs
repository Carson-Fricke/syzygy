//! A connection is only an accelerator. The engine supplies complete history on
//! every call. We keep a digest of the acknowledged prefix, never a second log.
use super::{Access, Backend, ChatGpt, Error, ResponseStream, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::ErrorKind,
    net::{TcpStream, ToSocketAddrs},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use syzygy_runtime_contracts::model::{Cancellation, ModelReply, ProviderBinding};
use tungstenite::{Message, WebSocket, client::IntoClientRequest, stream::MaybeTlsStream};

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;
pub(super) const MAX_IDLE: Duration = Duration::from_secs(240);
const HANDSHAKE: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(100);
use crate::stream::STREAM_LIMIT as LIMIT;

#[derive(Default)]
pub(crate) struct Session {
    state: Arc<Mutex<State>>,
}
#[derive(Default)]
struct State {
    idle: Option<Idle>,
    http_only: bool,
    authorization: Option<[u8; 32]>,
    turn_state: Option<header::HeaderValue>,
}
struct Idle {
    socket: Socket,
    cursor: Cursor,
    since: Instant,
}

struct Prefix {
    digest: Sha256,
    count: usize,
}
struct Cursor {
    hash: [u8; 32],
    count: usize,
    response: String,
}
impl Prefix {
    fn new(options: &Value) -> Self {
        let mut digest = Sha256::new();
        digest.update(options.to_string().as_bytes());
        Self { digest, count: 0 }
    }
    fn append(&mut self, items: &[Value]) {
        let mut scratch = Vec::new();
        for item in items {
            self.digest.update([0]);
            scratch.clear();
            serde_json::to_writer(&mut scratch, item).expect("JSON value to memory");
            self.digest.update(&scratch);
            self.count += 1;
        }
    }
    fn finish(self, response: String) -> Cursor {
        Cursor {
            hash: self.digest.finalize().into(),
            count: self.count,
            response,
        }
    }
}

/// Derive the incremental wire representation only for an exact continuation.
/// A branch, changed tools/permissions, edited input or checkpoint invalidates it.
fn create(mut body: Value, previous: Option<&Cursor>) -> Result<(Value, Prefix), Error> {
    let Value::Array(mut items) = body["input"].take() else {
        return Err(Error::Invalid("Missing Responses input"));
    };
    let mut prefix = Prefix::new(&body);
    let mut matched = 0;
    if let Some(cursor) = previous
        && cursor.count <= items.len()
    {
        prefix.append(&items[..cursor.count]);
        matched = cursor.count;
        let hash: [u8; 32] = prefix.digest.clone().finalize().into();
        if hash == cursor.hash {
            body["previous_response_id"] = json!(cursor.response);
        }
    }
    prefix.append(&items[matched..]);
    if body.get("previous_response_id").is_some() {
        items.drain(..matched);
    }
    body["input"] = Value::Array(items);
    body["type"] = json!("response.create");
    body.as_object_mut().expect("object").remove("stream");
    Ok((body, prefix))
}

pub(crate) struct Exchange {
    state: Arc<Mutex<State>>,
    socket: Socket,
    prefix: Prefix,
    cancellation: Option<Cancellation>,
    idle: Duration,
    bytes: usize,
}

fn cancelled(signal: Option<&Cancellation>) -> Result<(), Error> {
    if signal.is_some_and(Cancellation::cancelled) {
        return Err(Error::Interrupted);
    }
    Ok(())
}
fn tcp(socket: &Socket) -> &TcpStream {
    match socket.get_ref() {
        MaybeTlsStream::Plain(stream) => stream,
        MaybeTlsStream::Rustls(stream) => &stream.sock,
        _ => unreachable!("only plain loopback or rustls"),
    }
}
fn disconnected() -> Error {
    Error::Transport("Codex WebSocket disconnected".into())
}

impl Exchange {
    fn send(&mut self, request: &Value) -> Result<(), Error> {
        cancelled(self.cancellation.as_ref())?;
        self.bytes = 0;
        self.socket
            .send(Message::Text(request.to_string().into()))
            .map_err(|_| disconnected())
    }

    pub(crate) fn event(&mut self) -> Result<Value, Error> {
        let start = Instant::now();
        loop {
            cancelled(self.cancellation.as_ref())?;
            if start.elapsed() > self.idle {
                return Err(disconnected());
            }
            let msg = match self.socket.read() {
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(_) | Ok(Message::Close(_)) => return Err(disconnected()),
                Ok(Message::Ping(_)) => {
                    self.socket.flush().map_err(|_| disconnected())?;
                    continue;
                }
                Ok(Message::Text(text)) => text,
                Ok(Message::Pong(_)) => continue,
                _ => return Err(Error::Invalid("Unexpected WebSocket frame")),
            };
            self.bytes = self.bytes.saturating_add(msg.len());
            if self.bytes > LIMIT {
                return Err(Error::Invalid("Responses stream exceeded its size limit"));
            }
            return serde_json::from_str(&msg)
                .map_err(|_| Error::Invalid("invalid Responses event JSON"));
        }
    }
    pub(crate) fn complete(
        mut self,
        binding: &ProviderBinding,
        reply: &ModelReply,
    ) -> Result<(), Error> {
        self.prefix
            .append(crate::wire::native_output(binding, reply)?);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.idle = Some(Idle {
            socket: self.socket,
            cursor: self.prefix.finish(reply.id.clone()),
            since: Instant::now(),
        });
        state.http_only = false;
        Ok(())
    }
}

fn connect(
    client: &ChatGpt,
    headers: &header::HeaderMap,
) -> Result<(Socket, header::HeaderMap), Error> {
    let mut url = syzygy_provider_http::endpoint(&client.api, "responses", "Codex")
        .map_err(|_| Error::Invalid("Invalid Codex URL"))?;
    syzygy_provider_http::check_destination(&url)
        .map_err(|_| Error::Invalid("External provider requests disabled"))?;
    url.set_scheme(if url.scheme() == "https" { "wss" } else { "ws" })
        .map_err(|_| Error::Invalid("Invalid Codex scheme"))?;
    let host = url.host_str().ok_or(Error::Invalid("missing Codex host"))?;
    let start = Instant::now();
    let tcp_stream = (
        host,
        url.port_or_known_default()
            .ok_or(Error::Invalid("missing port"))?,
    )
        .to_socket_addrs()
        .map_err(|_| disconnected())?
        .find_map(|addr| {
            TcpStream::connect_timeout(&addr, HANDSHAKE.saturating_sub(start.elapsed())).ok()
        })
        .ok_or_else(disconnected)?;
    tcp_stream
        .set_read_timeout(Some(HANDSHAKE))
        .map_err(|_| disconnected())?;
    tcp_stream
        .set_write_timeout(Some(HANDSHAKE))
        .map_err(|_| disconnected())?;
    let _ = tcp_stream.set_nodelay(true);
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|_| Error::Invalid("Invalid WebSocket request"))?;
    request.headers_mut().extend(headers.clone());
    request.headers_mut().insert(
        "openai-beta",
        header::HeaderValue::from_static("responses_websockets=2026-02-06"),
    );
    let config = tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(LIMIT))
        .max_frame_size(Some(LIMIT));
    let (socket, response) =
        match tungstenite::client_tls_with_config(request, tcp_stream, Some(config), None) {
            Ok(pair) => pair,
            Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r)))
                if matches!(r.status().as_u16(), 401 | 403 | 429) =>
            {
                return Err(crate::check_status(
                    r.status(),
                    r.headers().clone(),
                    r.body().as_deref().unwrap_or_default(),
                )
                .unwrap_err());
            }
            Err(_) => return Err(disconnected()),
        };
    tcp(&socket)
        .set_read_timeout(Some(POLL))
        .map_err(|_| disconnected())?;
    Ok((socket, response.into_parts().0.headers))
}

impl Session {
    pub(super) fn reusable(&self) -> bool {
        !self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .http_only
    }

    #[cfg(test)]
    pub(super) fn connected(&self) -> bool {
        self.state.lock().unwrap().idle.is_some()
    }
    fn remember(&self, headers: &header::HeaderMap) {
        if let Some(state) = headers.get("x-codex-turn-state") {
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .turn_state = Some(state.clone())
        }
    }

    pub(crate) fn stream(
        &self,
        client: &ChatGpt,
        access: &Access,
        mut body: Value,
        cancel: Option<&Cancellation>,
        binding: &ProviderBinding,
    ) -> Result<ResponseStream, Error> {
        cancelled(cancel)?;
        let mut headers = access.headers(Backend::Codex)?;
        headers.insert(
            header::USER_AGENT,
            header::HeaderValue::from_static(super::CLIENT_NAME),
        );
        headers.insert("originator", header::HeaderValue::from_static("syzygy"));
        if let Some(id) = body["prompt_cache_key"].as_str() {
            let id = header::HeaderValue::from_str(id)
                .map_err(|_| Error::Invalid("Invalid session identifier"))?;
            headers.insert("session_id", id.clone());
            headers.insert("thread_id", id);
        }
        body["client_metadata"] = json!({"originator":"syzygy"});
        // Standalone searches are independent of the chat's tool catalog.
        // Keep its WebSocket, continuation cursor and turn state intact.
        if matches!(body["tools"].as_array().map(Vec::as_slice), Some([tool]) if tool["type"] == "web_search")
        {
            return Session::default().http(client, headers, &body, cancel, binding);
        }
        let idle = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // An open socket is authenticated by its handshake. A fresh
            // grant must never keep using a previous bearer on that socket.
            let key: [u8; 32] = Sha256::digest(access.token.as_bytes()).into();
            if state.authorization != Some(key) {
                *state = State {
                    authorization: Some(key),
                    ..State::default()
                };
            }
            if let Some(value) = state.turn_state.clone() {
                headers.insert("x-codex-turn-state", value);
            }
            if state.http_only {
                drop(state);
                return self.http(client, headers, &body, cancel, binding);
            }
            // Only a validated completion reopens incremental delivery. If we
            // lose the connection after a write, the engine owns the retry.
            state.http_only = true;
            state.idle.take().filter(|i| i.since.elapsed() < MAX_IDLE)
        };
        let (socket, previous) = match idle {
            Some(idle) => (idle.socket, Some(idle.cursor)),
            None => match connect(client, &headers) {
                Ok((socket, response)) => {
                    self.remember(&response);
                    if let Some(value) = response.get("x-codex-turn-state") {
                        headers.insert("x-codex-turn-state", value.clone());
                    }
                    (socket, None)
                }
                Err(Error::Transport(_)) => {
                    return self.http(client, headers, &body, cancel, binding);
                }
                Err(e) => return Err(e),
            },
        };
        let (mut request, prefix) = create(body, previous.as_ref())?;
        let mut exchange = Exchange {
            state: self.state.clone(),
            socket,
            prefix,
            cancellation: cancel.cloned(),
            idle: client.idle,
            bytes: 0,
        };
        if previous.is_none() {
            request["generate"] = json!(false);
            let warm = exchange
                .send(&request)
                .and_then(|()| ResponseStream::prewarm(&mut exchange, binding));
            request.as_object_mut().unwrap().remove("generate");
            match warm {
                Ok(id) => {
                    request["previous_response_id"] = json!(id);
                    request["input"] = json!([]);
                }
                // A failed no-generation probe can fall back in this attempt.
                // Keep auth and rate-limit errors for the normal engine policy.
                Err(
                    Error::Transport(_)
                    | Error::Http {
                        status: 400 | 404 | 405 | 422 | 426,
                        ..
                    },
                ) => {
                    request.as_object_mut().unwrap().remove("type");
                    request["stream"] = json!(true);
                    return self.http(client, headers, &request, cancel, binding);
                }
                Err(e) => return Err(e),
            }
        }
        exchange.send(&request)?;
        Ok(ResponseStream::websocket(exchange, binding.clone()))
    }
    fn http(
        &self,
        client: &ChatGpt,
        mut headers: header::HeaderMap,
        body: &Value,
        cancel: Option<&Cancellation>,
        binding: &ProviderBinding,
    ) -> Result<ResponseStream, Error> {
        cancelled(cancel)?;
        let mut bytes = body.to_string().into_bytes();
        if bytes.len() > 1024 {
            bytes = zstd::stream::encode_all(&bytes[..], 1)
                .map_err(|_| Error::Invalid("Unable to compress Responses request"))?;
            headers.insert(
                header::CONTENT_ENCODING,
                header::HeaderValue::from_static("zstd"),
            );
        }
        let response = client.post_with_headers(headers, bytes, cancel)?;
        self.remember(response.headers());
        ChatGpt::decode(response, binding.clone())
    }
}

#[cfg(test)]
#[path = "../tests/unit/native.rs"]
mod tests;
