//! Shared Chat Completions transport and codec for API-key providers.

mod family;
mod wire;

use std::{collections::VecDeque, io::Read, sync::Arc, time::Duration};

use reqwest::{Client, Url, header};
use sha2::{Digest, Sha256};
use syzygy_provider_http::{Response, deliver, endpoint};
use syzygy_provider_projection::{
    CompletionStream, SseDecoder, http_failure, http_failure_usage, is_event_stream, retry_after,
};
use syzygy_runtime_contracts::model::{
    Capabilities, Frame, FrameStream, ModelItem, Provider, ProviderError, RequestOptions,
};

pub use syzygy_provider_projection::ToolNames;
use wire::Catalog;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Dialect {
    OpenRouter,
    DeepSeek,
}
impl Dialect {
    pub fn provider(self) -> &'static str {
        match self {
            Self::OpenRouter => "openrouter",
            Self::DeepSeek => "deepseek",
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub id: String,
    pub context_window: u32,
    pub output_limit: Option<u32>,
    pub parameters: Vec<String>,
    pub input: Vec<String>,
}

const STREAM_LIMIT: usize = 32 * 1024 * 1024;
/// Options the OpenRouter adapter can honor before a client is opened.
pub const CAPABILITIES: Capabilities = Capabilities {
    custom_tools: false,
    tool_choice: true,
    max_output_tokens: true,
    json_output: true,
};

/// Settings that stay the same for every request an `OpenRouter` sends.
#[derive(Clone, Debug)]
pub struct Settings {
    pub dialect: Dialect,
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
            dialect: Dialect::OpenRouter,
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
pub struct ChatCompletions {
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

impl ChatCompletions {
    pub fn new(api_key: &str, model: &str, settings: Settings) -> Result<Self, ProviderError> {
        if api_key.trim().is_empty() {
            return Err(ProviderError::auth("OpenRouter needs an API key"));
        }
        if model.trim().is_empty() {
            return Err(ProviderError::invalid("OpenRouter needs a model"));
        }
        let endpoint = endpoint(&settings.base_url, "chat/completions", "OpenRouter")?;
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
        // Each response runs its own runtime, so a pooled connection would be
        // driven by a runtime no later request runs: none is kept.
        let http = Client::builder()
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(0)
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

    /// Account-filtered catalog. Never follow redirects with a credential.
    pub fn discover(&self) -> Result<Vec<DiscoveredModel>, ProviderError> {
        use serde_json::Value;
        if self.settings.dialect != Dialect::OpenRouter {
            return Err(ProviderError::invalid("model discovery is not configured"));
        }
        let url = endpoint(&self.settings.base_url, "models/user", "OpenRouter")?;
        let response = deliver(
            || {
                self.http
                    .get(url.clone())
                    .header(header::ACCEPT, "application/json")
            },
            None,
            "OpenRouter",
        )?;
        if !response.status().is_success() {
            return Err(http_failure(
                response.status().as_u16(),
                None,
                "model discovery failed",
            ));
        }
        let invalid = || ProviderError::invalid("invalid account model list");
        let body: Value =
            serde_json::from_reader(response.take(16 * 1024 * 1024)).map_err(|_| invalid())?;
        let mut rows = std::collections::BTreeMap::new();
        for row in body["data"].as_array().ok_or_else(invalid)? {
            let id = row["id"]
                .as_str()
                .filter(|s| !s.is_empty() && s.trim() == *s)
                .ok_or_else(invalid)?
                .to_string();
            let names = |v: &Value| {
                v.as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|s| s.as_str().map(String::from))
                    .collect::<Vec<_>>()
            };
            let limit = |v: &Value| {
                v.as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&n| n > 0)
            };
            let info = DiscoveredModel {
                id: id.clone(),
                context_window: limit(&row["context_length"]).unwrap_or_default(),
                output_limit: limit(&row["top_provider"]["max_completion_tokens"]),
                parameters: names(&row["supported_parameters"]),
                input: names(&row["architecture"]["input_modalities"]),
            };
            if rows.insert(id, info).is_some() {
                return Err(invalid());
            }
        }
        Ok(rows.into_values().collect())
    }
}

use syzygy_provider_http::exchange::{Body, Codec, KeyTransport, Prepared, exchange};
use syzygy_runtime_contracts::model::ProviderModel;

pub struct Completions<'a>(pub &'a Settings);
impl Codec for Completions<'_> {
    fn render(&self, request: &Prepared<'_>, model: &ProviderModel) -> Result<Body, ProviderError> {
        let (catalog, body) = wire::prepare(
            &model.id,
            &request.binding.account,
            self.0,
            request.history,
            request.options,
        )?;
        Ok(Body::new(request, body, move |response| {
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
            Ok(Box::new(frames))
        }))
    }
}

impl Provider for ChatCompletions {
    fn wire(&self) -> syzygy_runtime_contracts::model::WireKind {
        use syzygy_runtime_contracts::model::WireKind;
        WireKind::ChatCompletions(match self.settings.dialect {
            Dialect::OpenRouter => syzygy_runtime_contracts::model::Dialect::OpenRouter,
            Dialect::DeepSeek => syzygy_runtime_contracts::model::Dialect::DeepSeek,
        })
    }

    fn binding(&self, _: &str) -> syzygy_runtime_contracts::model::ProviderBinding {
        syzygy_runtime_contracts::model::ProviderBinding {
            provider: self.settings.dialect.provider().into(),
            account: self.connection.clone(),
            model_id: self.model.clone(),
        }
    }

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
        let transport = KeyTransport {
            client: &self.http,
            endpoint: &self.endpoint,
            label: match self.settings.dialect {
                Dialect::DeepSeek => "DeepSeek",
                Dialect::OpenRouter => "OpenRouter",
            },
            fingerprint: &self.connection,
        };
        exchange(
            self,
            &Completions(&self.settings),
            &transport,
            history,
            options,
        )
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
