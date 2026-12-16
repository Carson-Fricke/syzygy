//! OpenRouter chat completions for the portable conversation runtime.

mod family;
mod wire;

use std::{collections::VecDeque, io::Read, net::IpAddr, sync::Arc, thread, time::Duration};

use reqwest::{Client, Url, header};
use sha2::{Digest, Sha256};
use syzygy_provider_http::{Response, SendError};
use syzygy_provider_projection::{
    CompletionStream, SseDecoder, http_failure, http_failure_usage, is_event_stream, retry_after,
};
use syzygy_runtime_contracts::model::{
    Capabilities, Frame, FrameStream, ModelItem, Provider, ProviderError, RequestOptions,
    checked_stream,
};

use wire::Catalog;

const PROVIDER: &str = "openrouter";
const STREAM_LIMIT: usize = 32 * 1024 * 1024;
/// Attempts for a request that never reached OpenRouter, and the pause before
/// the second; each later pause doubles.
const ATTEMPTS: u32 = 3;
const BACKOFF: Duration = Duration::from_millis(250);
/// Options the OpenRouter adapter can honor before a client is opened.
pub const CAPABILITIES: Capabilities = Capabilities {
    custom_tools: false,
    tool_choice: true,
    max_output_tokens: true,
    json_output: true,
};

/// How tool names appear on the wire, which has no namespaces.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ToolNames {
    /// `namespace__name`, or a stable digest when that would be ambiguous or
    /// longer than 64 characters.
    #[default]
    Namespaced,
    /// The tool's own name. Names must then be unique across namespaces.
    Flat,
}

/// Settings that stay the same for every request an `OpenRouter` sends.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The API root. Requests go to `{base_url}/chat/completions`. Plain HTTP
    /// is accepted only for a loopback host.
    pub base_url: String,
    /// The app OpenRouter credits, sent as `HTTP-Referer`.
    pub referer: Option<String>,
    /// The app's display name, sent as `X-Title`.
    pub title: Option<String>,
    /// Serve every request from this upstream provider only, with no fallbacks.
    pub upstream: Option<String>,
    pub tool_names: ToolNames,
    /// The identity replay evidence is bound to. By default a digest of the
    /// API key, so a conversation resumes only with the key it began with. A
    /// host that rotates keys within one conversation names a fixed identity.
    pub connection: Option<String>,
    /// How long to wait for a connection.
    pub connect_timeout: Duration,
    /// How long to wait for the response to start, and then for each part of it.
    pub timeout: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            base_url: "https://openrouter.ai/api/v1".into(),
            referer: None,
            title: None,
            upstream: None,
            tool_names: ToolNames::Namespaced,
            connection: None,
            connect_timeout: Duration::from_secs(15),
            timeout: Duration::from_secs(600),
        }
    }
}

/// OpenRouter chat completions for one API key and model. Each request brings
/// its own instructions, tools and reasoning effort.
pub struct OpenRouter {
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
    digest.update(b"syzygy:openrouter:api-key:v1\0");
    digest.update(api_key.as_bytes());
    format!("{:x}", digest.finalize())
}

/// The exact body `OpenRouter` sends for this history. It is rendered without
/// a key or network access, so a host can audit a request before it is sent.
pub fn request_body(
    model: &str,
    connection: &str,
    settings: &Settings,
    history: &[ModelItem],
    options: &RequestOptions,
) -> Result<String, ProviderError> {
    CAPABILITIES.check(options)?;
    wire::prepare(model, connection, settings, history, options).map(|(_, body)| body)
}

/// `{base_url}/chat/completions`. The key never crosses a network in clear text.
fn endpoint(base_url: &str) -> Result<Url, ProviderError> {
    let refused =
        || ProviderError::invalid("OpenRouter needs an https base URL, or http on a loopback host");
    let url = Url::parse(&format!(
        "{}/chat/completions",
        base_url.trim_end_matches('/')
    ))
    .map_err(|_| refused())?;
    let host = url.host_str().unwrap_or_default();
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback());
    match url.scheme() {
        "https" => Ok(url),
        "http" if loopback => Ok(url),
        _ => Err(refused()),
    }
}

/// A request that failed below HTTP. The transport's own text stays out of
/// the message.
fn transport_error(error: &reqwest::Error) -> ProviderError {
    if error.is_builder() {
        return ProviderError::invalid("could not build the OpenRouter request");
    }
    ProviderError::disconnected(if error.is_connect() {
        "OpenRouter is unreachable"
    } else if error.is_timeout() {
        "OpenRouter did not respond in time"
    } else {
        "the connection to OpenRouter failed"
    })
}

impl OpenRouter {
    pub fn new(api_key: &str, model: &str, settings: Settings) -> Result<Self, ProviderError> {
        if api_key.trim().is_empty() {
            return Err(ProviderError::auth("OpenRouter needs an API key"));
        }
        if model.trim().is_empty() {
            return Err(ProviderError::invalid("OpenRouter needs a model"));
        }
        let endpoint = endpoint(&settings.base_url)?;
        let connection = match &settings.connection {
            Some(identity) if identity.trim().is_empty() => {
                return Err(ProviderError::invalid(
                    "an empty OpenRouter replay identity",
                ));
            }
            Some(identity) => identity.clone(),
            None => connection(api_key),
        };
        let mut authorization = header::HeaderValue::from_str(&format!("Bearer {api_key}"))
            .map_err(|_| ProviderError::auth("invalid OpenRouter API key"))?;
        authorization.set_sensitive(true);
        let mut headers = header::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, authorization);
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        for (name, value) in [
            ("http-referer", &settings.referer),
            ("x-title", &settings.title),
        ] {
            if let Some(value) = value {
                let value = header::HeaderValue::from_str(value)
                    .map_err(|_| ProviderError::invalid(format!("invalid OpenRouter {name}")))?;
                headers.insert(header::HeaderName::from_static(name), value);
            }
        }
        let http = Client::builder()
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(settings.connect_timeout)
            .timeout(settings.timeout)
            .build()
            .map_err(|_| ProviderError::invalid("could not build the OpenRouter client"))?;
        Ok(Self {
            http,
            endpoint,
            model: model.into(),
            connection,
            settings,
        })
    }

    /// Send a request body. Only a request known never to have reached
    /// OpenRouter is sent again.
    fn send(&self, body: &str, options: &RequestOptions) -> Result<Response, ProviderError> {
        let send = || {
            let request = self.http.post(self.endpoint.clone()).body(body.to_owned());
            syzygy_provider_http::send(request, options.cancellation.as_ref())
        };
        let unsent =
            |error: &SendError| matches!(error, SendError::Transport(error) if error.is_connect());
        retrying(send, unsent, thread::sleep).map_err(|error| match error {
            SendError::Transport(error) => transport_error(&error),
            SendError::Local(error) => ProviderError::disconnected(error.to_string()),
        })
    }
}

/// Run `send` until it succeeds, fails in a way that may have reached the
/// server, or has made `ATTEMPTS` attempts, pausing between attempts.
fn retrying<T, E>(
    mut send: impl FnMut() -> Result<T, E>,
    unsent: impl Fn(&E) -> bool,
    mut pause: impl FnMut(Duration),
) -> Result<T, E> {
    let mut attempt = 1;
    loop {
        match send() {
            Err(error) if unsent(&error) && attempt < ATTEMPTS => {
                pause(BACKOFF * 2u32.pow(attempt - 1));
                attempt += 1;
            }
            outcome => return outcome,
        }
    }
}

impl Provider for OpenRouter {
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
        let response = self.send(&body, options)?;
        let status = response.status();
        if !status.is_success() {
            let header = response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok());
            let error = http_failure(
                status.as_u16(),
                retry_after(header),
                "OpenRouter refused the request",
            );
            let body: serde_json::Value =
                serde_json::from_reader(response.take(1024 * 1024)).unwrap_or_default();
            return Err(http_failure_usage(error, &body["usage"]));
        }
        let media = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok());
        if !media.is_some_and(is_event_stream) {
            return Err(ProviderError::invalid(
                "OpenRouter response is not an SSE stream",
            ));
        }
        let frames = Frames {
            response,
            catalog: Arc::new(catalog),
            decoder: SseDecoder::default(),
            completion: CompletionStream::default(),
            pending: VecDeque::new(),
            received: 0,
            eof: false,
            done: false,
        };
        Ok(checked_stream(history, frames))
    }
}

/// Frames pulled from one streamed completion. Dropping it closes the response.
struct Frames {
    response: Response,
    catalog: Arc<Catalog>,
    decoder: SseDecoder,
    completion: CompletionStream,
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
                let metadata = self.completion.take_metadata();
                return Some(Err(if metadata.is_empty() {
                    error
                } else {
                    self.catalog.failure(error, metadata.into())
                }));
            }
        }
    }
}

impl Frames {
    /// Decode the next SSE event, queueing its deltas and any completed reply.
    fn advance(&mut self) -> Result<(), ProviderError> {
        let Some(event) = self.decoder.next_event(self.eof)? else {
            return self.read();
        };
        let pending = &mut self.pending;
        let completion = self
            .completion
            .push(&event, |delta| pending.push_back(Frame::Delta(delta)))?;
        if let Some(completion) = completion {
            let reply = self.catalog.reply(completion)?;
            self.pending.push_back(Frame::Completed(reply));
            self.done = true;
        }
        Ok(())
    }

    fn read(&mut self) -> Result<(), ProviderError> {
        if self.eof {
            return Err(ProviderError::transient(
                "OpenRouter stream ended before [DONE]",
            ));
        }
        let mut buffer = [0u8; 8192];
        let count = self
            .response
            .read(&mut buffer)
            .map_err(|_| ProviderError::disconnected("the OpenRouter stream broke off"))?;
        self.received += count;
        if self.received > STREAM_LIMIT {
            return Err(ProviderError::invalid(
                "OpenRouter stream exceeds its byte limit",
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
