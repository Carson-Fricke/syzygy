//! Claude through the Anthropic Messages API, with an API key, for the
//! portable conversation runtime.
//!
//! Requests carry what Claude's own harness sends: adaptive thinking with
//! progress updates between tool calls, the request's effort, a cached
//! system prompt and conversation, and replies replayed with their native
//! thinking blocks. The adapter identifies itself as Syzygy.

mod stream;
mod wire;

use std::{collections::VecDeque, io::Read, time::Duration};

use reqwest::{Client, Url, header};
use serde_json::Value;
use sha2::{Digest, Sha256};
use syzygy_provider_http::{Response, deliver, endpoint};
use syzygy_provider_projection::{SseDecoder, http_failure, is_event_stream, retry_after};
use syzygy_runtime_contracts::model::{
    Capabilities, ErrorKind, Frame, FrameStream, ModelItem, Provider, ProviderError,
    RequestOptions, checked_stream,
};

use stream::{Assembler, Step};
pub use syzygy_provider_projection::ToolNames;
use wire::Catalog;

const PROVIDER: &str = "anthropic-messages";
/// How failures name the service.
const LABEL: &str = "Anthropic";
/// The API version every request is written for.
const VERSION: &str = "2026-10-21";
/// Progress updates between tool calls come back as readable thinking, and
/// a thinking block whose conversation changed is dropped instead of failing
/// the request.
const BETAS: &str = "thinking-display-updates-2026-08-18,thinking-binding-controls-2026-08-01";
const CLIENT_NAME: &str = concat!("Syzygy/", env!("CARGO_PKG_VERSION"));
const STREAM_LIMIT: usize = 64 * 1024 * 1024;
/// The longest reply a request allows when it sets no limit.
pub const DEFAULT_MAX_TOKENS: u32 = 64_000;
/// Options the adapter can honor before a client is opened. Replies can be
/// held to a JSON schema but not to any JSON object.
pub const CAPABILITIES: Capabilities = Capabilities {
    custom_tools: false,
    tool_choice: true,
    max_output_tokens: true,
    json_output: true,
};

/// Settings that stay the same for every request a `Claude` sends.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The API root. Requests go to `{base_url}/messages`. Plain HTTP is
    /// accepted only for a loopback host.
    pub base_url: String,
    pub tool_names: ToolNames,
    /// The identity replay evidence is bound to. By default a digest of the
    /// API key, so a conversation resumes only with the key it began with. A
    /// host that rotates keys within one organization names a fixed identity.
    pub connection: Option<String>,
    /// How long to wait for a connection.
    pub connect_timeout: Duration,
    /// How long the response may send nothing. Long replies keep the stream
    /// alive, so there is no limit on a whole response.
    pub idle_timeout: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            base_url: "https://api.anthropic.com/v1".into(),
            tool_names: ToolNames::Namespaced,
            connection: None,
            connect_timeout: Duration::from_secs(15),
            idle_timeout: Duration::from_secs(300),
        }
    }
}

/// The Messages API for one API key and model. Each request brings its own
/// instructions, tools and effort.
pub struct Claude {
    http: Client,
    endpoint: Url,
    model: String,
    connection: String,
    settings: Settings,
}

/// The credential-free identity of an API key, which replay evidence is bound
/// to. Rotating the key changes it, even when both keys belong to one account.
pub fn connection(api_key: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"syzygy:anthropic:api-key:v1\0");
    digest.update(api_key.as_bytes());
    format!("{:x}", digest.finalize())
}

/// The exact body `Claude` sends for this history. It is rendered without a
/// key or network access, so a host can audit a request before it is sent.
pub fn request_body(
    model: &str,
    connection: &str,
    settings: &Settings,
    history: &[ModelItem],
    options: &RequestOptions,
) -> Result<Value, ProviderError> {
    CAPABILITIES.check(options)?;
    wire::prepare(model, connection, settings, history, options).map(|(_, body)| body)
}

impl Claude {
    pub fn new(api_key: &str, model: &str, settings: Settings) -> Result<Self, ProviderError> {
        if api_key.trim().is_empty() {
            return Err(ProviderError::auth("Claude needs an Anthropic API key"));
        }
        if model.trim().is_empty() {
            return Err(ProviderError::invalid("Claude needs a model"));
        }
        let endpoint = endpoint(&settings.base_url, "messages", LABEL)?;
        let connection = match &settings.connection {
            Some(identity) if identity.trim().is_empty() => {
                return Err(ProviderError::invalid("an empty Claude replay identity"));
            }
            Some(identity) => identity.clone(),
            None => connection(api_key),
        };
        let mut key = header::HeaderValue::from_str(api_key)
            .map_err(|_| ProviderError::auth("invalid Anthropic API key"))?;
        key.set_sensitive(true);
        let mut headers = header::HeaderMap::new();
        headers.insert("x-api-key", key);
        for (name, value) in [
            ("anthropic-version", VERSION),
            ("anthropic-beta", BETAS),
            ("accept", "text/event-stream"),
            ("content-type", "application/json"),
        ] {
            headers.insert(name, header::HeaderValue::from_static(value));
        }
        // Each response runs its own runtime, so a pooled connection would be
        // driven by a runtime no later request runs: none is kept.
        let http = Client::builder()
            .default_headers(headers)
            .user_agent(CLIENT_NAME)
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(0)
            .connect_timeout(settings.connect_timeout)
            .read_timeout(settings.idle_timeout)
            .build()
            .map_err(|_| ProviderError::invalid("could not build the Anthropic client"))?;
        Ok(Self {
            http,
            endpoint,
            model: model.into(),
            connection,
            settings,
        })
    }

    /// Send a request body. Only a request known never to have reached
    /// Anthropic is sent again.
    fn send(&self, body: &str, options: &RequestOptions) -> Result<Response, ProviderError> {
        deliver(
            || self.http.post(self.endpoint.clone()).body(body.to_owned()),
            options.cancellation.as_ref(),
            LABEL,
        )
    }
}

impl Provider for Claude {
    fn connection(&self) -> &str {
        &self.connection
    }

    fn capabilities(&self) -> Capabilities {
        CAPABILITIES
    }

    fn stream(
        &self,
        history: &[ModelItem],
        options: &RequestOptions,
    ) -> Result<FrameStream, ProviderError> {
        self.capabilities().check(options)?;
        let (catalog, body) = wire::prepare(
            &self.model,
            &self.connection,
            &self.settings,
            history,
            options,
        )?;
        let response = self.send(&body.to_string(), options)?;
        let status = response.status();
        if !status.is_success() {
            return Err(refused(status.as_u16(), response));
        }
        let media = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok());
        if !media.is_some_and(is_event_stream) {
            return Err(ProviderError::invalid(
                "the Anthropic response is not an SSE stream",
            ));
        }
        let frames = Frames {
            response,
            catalog,
            decoder: SseDecoder::default(),
            assembler: Assembler::default(),
            pending: VecDeque::new(),
            received: 0,
            eof: false,
            done: false,
        };
        Ok(checked_stream(history, frames))
    }

    fn audit(&self, history: &[ModelItem], options: &RequestOptions) -> Option<Value> {
        request_body(
            &self.model,
            &self.connection,
            &self.settings,
            history,
            options,
        )
        .ok()
    }
}

/// The failure for a response that refused the request, with Anthropic's
/// error type, message and request id. Anthropic's `x-should-retry` advice
/// decides whether repeating the request can help.
fn refused(status: u16, response: Response) -> ProviderError {
    let headers = response.headers();
    let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let wait = retry_after(text("retry-after"));
    let retry = text("x-should-retry").map(str::to_owned);
    let request = text("request-id").map(str::to_owned);
    let body: Value = serde_json::from_reader(response.take(1024 * 1024)).unwrap_or_default();
    let kind = body["error"]["type"].as_str().unwrap_or("error");
    let detail: String = body["error"]["message"]
        .as_str()
        .unwrap_or("no details")
        .chars()
        .take(500)
        .collect();
    let mut message = format!("Anthropic refused the request ({kind}): {detail}");
    if let Some(request) = request {
        message.push_str(&format!(" [request {request}]"));
    }
    let mut error = http_failure(status, wait, message);
    let transient = matches!(error.kind, ErrorKind::Transient { .. });
    if kind == "billing_error" {
        // Only the account holder can fix billing, as with a bad key.
        error.kind = ErrorKind::Auth;
    } else if retry.as_deref() == Some("false") && transient {
        error.kind = ErrorKind::Rejected;
    } else if retry.as_deref() == Some("true") && error.kind == ErrorKind::Rejected {
        error.kind = ErrorKind::Transient { retry_after: wait };
    }
    error
}

/// Frames pulled from one streamed message. Dropping it closes the response.
struct Frames {
    response: Response,
    catalog: Catalog,
    decoder: SseDecoder,
    assembler: Assembler,
    pending: VecDeque<Frame>,
    received: usize,
    eof: bool,
    done: bool,
}

impl Iterator for Frames {
    type Item = Result<Frame, ProviderError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(frame) = self.pending.pop_front() {
                return Some(Ok(frame));
            }
            if self.done {
                return None;
            }
            if let Err(error) = self.advance() {
                self.done = true;
                return Some(Err(self.catalog.failure(error, self.assembler.partial())));
            }
        }
    }
}

impl Frames {
    /// Decode the next SSE event, queueing its delta and any completed reply.
    fn advance(&mut self) -> Result<(), ProviderError> {
        let Some(data) = self.decoder.next_event(self.eof)? else {
            return self.read();
        };
        let event: Value = serde_json::from_str(&data)
            .map_err(|_| ProviderError::invalid("Anthropic sent an unreadable stream event"))?;
        match self.assembler.push(&event)? {
            Step::Nothing => {}
            Step::Delta(delta) => self.pending.push_back(Frame::Delta(delta)),
            Step::Message(message) => {
                let reply = self.catalog.reply(message)?;
                self.pending.push_back(Frame::Completed(reply));
                self.done = true;
            }
        }
        Ok(())
    }

    fn read(&mut self) -> Result<(), ProviderError> {
        if self.eof {
            return Err(ProviderError::transient(
                "the Anthropic stream ended before the message did",
            ));
        }
        let mut buffer = [0u8; 8192];
        let count = self
            .response
            .read(&mut buffer)
            .map_err(|_| ProviderError::disconnected("the Anthropic stream broke off"))?;
        self.received += count;
        if self.received > STREAM_LIMIT {
            return Err(ProviderError::invalid(
                "the Anthropic stream exceeds its byte limit",
            ));
        }
        self.eof = count == 0;
        self.decoder.push(&buffer[..count])?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/unit/provider.rs"]
mod tests;
