//! Claude through the Anthropic Messages API, with an API key or a Claude Code
//! subscription, for the portable conversation runtime.
//!
//! Requests carry what Claude's own harness sends: adaptive thinking with
//! progress updates between tool calls, the request's effort, a cached
//! system prompt and conversation, and replies replayed with their native
//! thinking blocks. API-key requests identify themselves as Syzygy;
//! subscription requests use the stored subscription grant and request
//! identity.
//!
//! Images and PDF and text documents go as image and document blocks. A
//! stored file is uploaded once to the Files API, to expire after
//! `Settings::file_lifetime`, and requests refer to it by its id while the
//! upload lasts; a file that could not be uploaded goes inline.

pub mod catalog;
pub mod claude_subscription;
mod stream;
mod wire;

use std::{
    collections::{HashSet, VecDeque},
    io::Read,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use reqwest::{Client, Url, header, multipart};
use serde_json::Value;
use sha2::{Digest, Sha256};
use syzygy_provider_http::{Response, deliver, endpoint};
use syzygy_provider_projection::{
    Kind, SseDecoder, http_failure, is_event_stream, kind, retry_after,
};
use syzygy_runtime_contracts::model::{
    ErrorKind, FileRef, Files, Frame, ModelItem, Part, ProviderError, RequestOptions, ServedModel,
    Support, Transport, Uploaded,
};

pub use claude_subscription::{
    connect as claude_subscription_connect, sign_in as claude_subscription_sign_in,
    sign_out as claude_subscription_sign_out, subscription_scope,
};
use stream::{Assembler, Step};
pub use syzygy_provider_projection::ToolNames;
use wire::{Catalog, Sources};

const PROVIDER: &str = "anthropic-messages";
/// How failures name the service.
const LABEL: &str = "Anthropic";
/// The API version every request is written for.
const VERSION: &str = "2026-10-21";
/// Progress updates between tool calls come back as readable thinking, a
/// thinking block whose conversation changed is dropped instead of failing
/// the request, and a conversation can change its effort partway.
const BETAS: &str = "context-management-2025-06-27,thinking-display-updates-2026-08-18,thinking-binding-controls-2026-08-01,mid-conversation-output-config-2026-07-01";
const CLIENT_NAME: &str = concat!("Syzygy/", env!("CARGO_PKG_VERSION"));
const STREAM_LIMIT: usize = 64 * 1024 * 1024;
/// The longest reply a request allows when it sets no limit.
pub const DEFAULT_MAX_TOKENS: u32 = 64_000;
/// Options the adapter can honor before a client is opened. Replies can be
/// held to a JSON schema but not to any JSON object.
pub const SUPPORT: Support = {
    let mut support = Support::basic();

    support.freeform_tools = false;
    support.tool_choice = true;
    support.max_output_tokens = true;
    support.json_output = true;
    support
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
    /// How long a file uploaded to the Files API lasts there, between an
    /// hour and 90 days. `None` uploads nothing and sends every file inline.
    pub file_lifetime: Option<Duration>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            base_url: "https://api.anthropic.com/v1".into(),
            tool_names: ToolNames::Namespaced,
            connection: None,
            connect_timeout: Duration::from_secs(15),
            idle_timeout: Duration::from_secs(300),
            file_lifetime: Some(Duration::from_secs(7 * 24 * 60 * 60)),
        }
    }
}

enum Authentication {
    ApiKey { http: Client, uploads: Client },
    Subscription(Arc<claude_subscription::Subscription>),
}

/// The Messages API for one API key or subscription and model. Each request
/// brings its own instructions, tools and effort.
pub struct Claude {
    endpoint: Url,
    files: Url,
    model: String,
    connection: String,
    settings: Settings,
    auth: Authentication,
}

fn http_client(
    headers: header::HeaderMap,
    user_agent: &str,
    settings: &Settings,
) -> Result<Client, ProviderError> {
    // Each response runs its own runtime, so a pooled connection would be
    // driven by a runtime no later request runs: none is kept.
    Client::builder()
        .default_headers(headers)
        .user_agent(user_agent)
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(0)
        .connect_timeout(settings.connect_timeout)
        .read_timeout(settings.idle_timeout)
        .build()
        .map_err(|_| ProviderError::invalid("could not build the Anthropic client"))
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
    catalog::model(model).support.check(options)?;
    let sources = Sources {
        files: options.files.as_ref(),
        connection,
        until: until(settings),
        audit: true,
    };
    wire::prepare(model, connection, settings, history, options, &sources).map(|(_, body)| body)
}

/// The shortest an upload may still last for a request to refer to it:
/// an hour, or half the uploads' lifetime if that is shorter.
fn until(settings: &Settings) -> u64 {
    let margin = settings.file_lifetime.map_or(Duration::ZERO, |lifetime| {
        (lifetime / 2).min(Duration::from_secs(3600))
    });
    now().saturating_add(millis(margin))
}

fn now() -> u64 {
    millis(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default(),
    )
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Every stored file a history refers to, once each.
fn stored_files(history: &[ModelItem]) -> Vec<&FileRef> {
    let mut seen = HashSet::new();
    let parts = history.iter().flat_map(|item| match item {
        ModelItem::User(parts) | ModelItem::Agent { parts, .. } => parts.iter().collect::<Vec<_>>(),
        ModelItem::Assistant { results, .. } => results
            .iter()
            .flat_map(|result| &result.output.parts)
            .collect(),
        ModelItem::Developer(_) | ModelItem::Reasoning(_) => Vec::new(),
    });
    parts
        .filter_map(|part| match part {
            Part::File(file) if seen.insert(&file.sha256) => Some(file),
            _ => None,
        })
        .collect()
}

fn replay_identity(
    settings: &Settings,
    default: impl FnOnce() -> String,
) -> Result<String, ProviderError> {
    match &settings.connection {
        Some(identity) if identity.trim().is_empty() => {
            Err(ProviderError::invalid("an empty Claude replay identity"))
        }
        Some(identity) => Ok(identity.clone()),
        None => Ok(default()),
    }
}

impl Claude {
    pub fn new(api_key: &str, model: &str, settings: Settings) -> Result<Self, ProviderError> {
        if api_key.trim().is_empty() {
            return Err(ProviderError::auth("Claude needs an Anthropic API key"));
        }
        if model.trim().is_empty() {
            return Err(ProviderError::invalid("Claude needs a model"));
        }
        let files = endpoint(&settings.base_url, "files", LABEL)?;
        let endpoint = endpoint(&settings.base_url, "messages", LABEL)?;
        let connection = replay_identity(&settings, || connection(api_key))?;
        let mut key = header::HeaderValue::from_str(api_key)
            .map_err(|_| ProviderError::auth("invalid Anthropic API key"))?;
        key.set_sensitive(true);
        let mut headers = header::HeaderMap::new();
        headers.insert("x-api-key", key.clone());
        let mut upload_headers = header::HeaderMap::new();
        upload_headers.insert("x-api-key", key);
        upload_headers.insert(
            "anthropic-version",
            header::HeaderValue::from_static(VERSION),
        );
        upload_headers.insert(
            "accept",
            header::HeaderValue::from_static("application/json"),
        );
        for (name, value) in [
            ("anthropic-version", VERSION),
            ("anthropic-beta", BETAS),
            ("accept", "text/event-stream"),
            ("content-type", "application/json"),
        ] {
            headers.insert(name, header::HeaderValue::from_static(value));
        }
        let http = http_client(headers, CLIENT_NAME, &settings)?;
        let uploads = http_client(upload_headers, CLIENT_NAME, &settings)?;
        Ok(Self {
            endpoint,
            files,
            model: model.into(),
            connection,
            settings,
            auth: Authentication::ApiKey { http, uploads },
        })
    }

    pub fn subscription(model: &str, settings: Settings) -> Result<Self, ProviderError> {
        if model.trim().is_empty() {
            return Err(ProviderError::invalid("Claude needs a model"));
        }
        let subscription = Arc::new(claude_subscription::Subscription::load()?);
        let connection = replay_identity(&settings, || subscription.scope().to_owned())?;
        let files = endpoint(&settings.base_url, "files", LABEL)?;
        let mut endpoint = endpoint(&settings.base_url, "messages", LABEL)?;
        endpoint.set_query(Some("beta=true"));
        Ok(Self {
            endpoint,
            files,
            model: model.into(),
            connection,
            settings,
            auth: Authentication::Subscription(subscription),
        })
    }

    fn subscription_client(&self, token: &str, uploads: bool) -> Result<Client, ProviderError> {
        let bearer = header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| ProviderError::auth("invalid Claude Code subscription token"))?;
        let mut bearer = bearer;
        bearer.set_sensitive(true);
        let mut headers = header::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, bearer);
        headers.insert(
            "anthropic-version",
            header::HeaderValue::from_static(claude_subscription::REQUEST_VERSION),
        );
        headers.insert(
            "anthropic-beta",
            header::HeaderValue::from_static(claude_subscription::BETAS),
        );
        headers.insert("x-app", header::HeaderValue::from_static("cli"));
        if uploads {
            headers.insert(
                header::ACCEPT,
                header::HeaderValue::from_static("application/json"),
            );
        } else {
            headers.insert(
                header::ACCEPT,
                header::HeaderValue::from_static("text/event-stream"),
            );
            headers.insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("application/json"),
            );
        }
        http_client(headers, claude_subscription::USER_AGENT, &self.settings)
    }

    /// The models this key's account can use, newest first, that the adapter
    /// can run.
    pub fn models(&self) -> Result<Vec<ServedModel>, ProviderError> {
        let url = endpoint(&self.settings.base_url, "models", LABEL)?;
        let response = match &self.auth {
            Authentication::ApiKey { uploads, .. } => {
                let get = || uploads.get(url.clone()).query(&[("limit", "1000")]);
                deliver(get, None, LABEL)?
            }
            Authentication::Subscription(subscription) => {
                let token = subscription.bearer()?;
                let client = self.subscription_client(&token, true)?;
                let get = || client.get(url.clone()).query(&[("limit", "1000")]);
                deliver(get, None, LABEL)?
            }
        };
        let status = response.status();
        if !status.is_success() {
            return Err(refused(status.as_u16(), response));
        }
        let invalid = || ProviderError::invalid("invalid Claude model list");
        let list: Value =
            serde_json::from_reader(response.take(16 * 1024 * 1024)).map_err(|_| invalid())?;
        let rows = list["data"].as_array().ok_or_else(invalid)?;
        Ok(rows.iter().filter_map(catalog::listed).collect())
    }

    /// Upload each stored file the history refers to that has no upload
    /// lasting past `until`, and remember the upload. A file that fails to
    /// upload is sent inline.
    fn upload_files(&self, history: &[ModelItem], options: &RequestOptions, until: u64) {
        let (Some(files), Some(lifetime)) = (&options.files, self.settings.file_lifetime) else {
            return;
        };
        let lifetime = lifetime.clamp(Duration::from_secs(3600), Duration::from_secs(7_776_000));
        for file in stored_files(history) {
            let Some(kind) = kind(&file.media_type) else {
                continue;
            };
            if files.uploaded(&self.connection, file, until).is_some() {
                continue;
            }
            let expires = now().saturating_add(millis(lifetime));
            if let Some(id) = self.upload(files, file, kind, lifetime, options) {
                let upload = Uploaded {
                    id,
                    expires: Some(expires),
                };
                files.record_upload(&self.connection, file, &upload);
            }
        }
    }

    /// Upload one file; `None` if it could not be.
    fn upload(
        &self,
        files: &Files,
        file: &FileRef,
        kind: Kind,
        lifetime: Duration,
        options: &RequestOptions,
    ) -> Option<String> {
        let bytes = files.read(file).ok()?;
        // A text document is read as plain text whatever its text type.
        let media_type = match kind {
            Kind::Text => "text/plain",
            Kind::Image | Kind::Pdf => file.media_type.as_str(),
        };
        let name = file.name.clone().unwrap_or_else(|| {
            match kind {
                Kind::Image => "image",
                Kind::Pdf => "document.pdf",
                Kind::Text => "document.txt",
            }
            .to_owned()
        });
        multipart::Part::bytes(Vec::new())
            .mime_str(media_type)
            .ok()?;
        let form = || {
            let part = multipart::Part::bytes(bytes.clone())
                .file_name(name.clone())
                .mime_str(media_type)
                .expect("the media type was checked");
            multipart::Form::new()
                .part("file", part)
                .text("expires_in_seconds", lifetime.as_secs().to_string())
        };
        let response = match &self.auth {
            Authentication::ApiKey { uploads, .. } => {
                let build = || uploads.post(self.files.clone()).multipart(form());
                deliver(build, options.cancellation.as_ref(), LABEL).ok()?
            }
            Authentication::Subscription(subscription) => {
                let token = subscription.bearer().ok()?;
                let client = self.subscription_client(&token, true).ok()?;
                let build = || client.post(self.files.clone()).multipart(form());
                deliver(build, options.cancellation.as_ref(), LABEL).ok()?
            }
        };
        if !response.status().is_success() {
            return None;
        }
        let body: Value = serde_json::from_reader(response.take(1024 * 1024)).ok()?;
        body["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    }
}

use syzygy_provider_http::exchange::KeyTransport;
use syzygy_runtime_contracts::model::ProviderModel;
use syzygy_runtime_contracts::model::{Account, Body, Codec, EventStream, Prepared};

pub struct Messages<'a> {
    pub settings: &'a Settings,
    pub until: u64,
}
impl Codec for Messages<'_> {
    fn render(&self, request: &Prepared<'_>, model: &ProviderModel) -> Result<Body, ProviderError> {
        let sources = Sources {
            files: request.options.files.as_ref(),
            connection: &request.binding.account,
            until: self.until,
            audit: false,
        };
        let (catalog, body) = wire::prepare(
            &model.id,
            &request.binding.account,
            self.settings,
            request.history,
            request.options,
            &sources,
        )?;
        Ok(Body::new(request, body.to_string(), move |response| {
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
            Ok(Box::new(frames))
        }))
    }
}

impl Transport for Claude {
    fn wire(&self) -> syzygy_runtime_contracts::model::WireKind {
        use syzygy_runtime_contracts::model::WireKind;
        WireKind::AnthropicMessages
    }

    fn model_id(&self) -> Option<&str> {
        Some(&self.model)
    }

    fn connection(&self) -> &str {
        &self.connection
    }

    fn support(&self) -> Support {
        SUPPORT
    }

    fn codec(&self, request: &Prepared<'_>) -> Result<Box<dyn Codec + '_>, ProviderError> {
        let until = until(&self.settings);
        self.upload_files(request.history, request.options, until);
        Ok(Box::new(Messages {
            settings: &self.settings,
            until,
        }))
    }
    fn send(&self, body: Body, account: &Account) -> Result<EventStream, ProviderError> {
        match &self.auth {
            Authentication::ApiKey { http, .. } => {
                let transport = KeyTransport {
                    client: http,
                    endpoint: &self.endpoint,
                    label: LABEL,
                    fingerprint: &self.connection,
                };
                transport.send(body, account)
            }
            Authentication::Subscription(subscription) => {
                if account.fingerprint != self.connection {
                    return Err(ProviderError::auth("the Claude Code account changed"));
                }
                body.deliver(account, |payload, cancellation| {
                    let token = subscription.bearer()?;
                    let client = self.subscription_client(&token, false)?;
                    deliver(
                        || client.post(self.endpoint.clone()).body(payload.clone()),
                        cancellation,
                        LABEL,
                    )
                })
            }
        }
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
