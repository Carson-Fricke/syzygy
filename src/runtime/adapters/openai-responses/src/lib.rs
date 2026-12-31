//! ChatGPT and Codex connections sharing one Responses transport over HTTP and SSE.
//!
//! The conversation runtime owns durable tool admission. This adapter renders
//! settled history and preserves native items for the selected account and model.

mod account;
mod auth;
pub mod catalog;
mod codex_account;
mod native;
mod pool;
mod stream;
mod usage;
use syzygy_codec_responses as wire;
pub use wire::finish_outcome;

use std::{error::Error as StdError, fmt, io::Read, sync::Arc, time::Duration};

use reqwest::{Url, blocking::Client, header};
use serde::de::DeserializeOwned;
use syzygy_provider_projection::{http_failure, http_failure_usage, is_event_stream, retry_after};
use syzygy_runtime_contracts::model::{ModelItem, ProviderError, ServedModel, Support, Transport};

pub use account::AccountStore;
pub use auth::{HostId, Session};
pub use syzygy_runtime_contracts::model::{
    FunctionTool, OutputFormat, RequestOptions, Tool, ToolChoice, ToolNamespace,
};
pub use wire::Protocol;

use stream::ResponseStream;
use syzygy_runtime_contracts::model::ProviderBinding;

const PROVIDER: &str = "openai-responses";

/// Settings of the ChatGPT Responses wire that stay the same for every
/// request a provider sends.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    pub parallel_tool_calls: bool,
    /// Encode declarations in an App Server additional_tools input item.
    pub protocol: Protocol,
    pub reasoning_summary: Option<String>,
    pub prompt_cache_key: Option<String>,
    /// Return reasoning in the encrypted form a later request can replay,
    /// since nothing is stored with the provider.
    pub encrypted_reasoning: bool,
    /// How much the model writes: `low`, `medium` or `high`.
    pub verbosity: Option<String>,
}

impl Settings {
    pub fn app_server(model: &str) -> Self {
        Self {
            protocol: Protocol::AppServer,
            ..Self::codex(model)
        }
    }
    /// Codex generation defaults using standard Responses tool declarations.
    pub fn codex(model: &str) -> Self {
        Self {
            parallel_tool_calls: true,
            encrypted_reasoning: true,
            verbosity: crate::catalog::verbosity(model),
            ..Self::default()
        }
    }
}

impl<'a> From<&'a Settings> for wire::Format<'a> {
    fn from(settings: &'a Settings) -> Self {
        Self {
            replay_provider: PROVIDER,
            parallel_tool_calls: settings.parallel_tool_calls,
            protocol: settings.protocol,
            reasoning_summary: settings.reasoning_summary.as_deref(),
            prompt_cache_key: settings.prompt_cache_key.as_deref(),
            encrypted_reasoning: settings.encrypted_reasoning,
            verbosity: settings.verbosity.as_deref(),
        }
    }
}

impl From<wire::Error> for Error {
    fn from(error: wire::Error) -> Self {
        match error {
            wire::Error::Invalid(message) => Self::Invalid(message),
            wire::Error::Media(message) => Self::Transport(message),
        }
    }
}

/// Options the Responses adapter can honor before a session is opened.
pub const SUPPORT: Support = {
    let mut support = Support::basic();

    support.freeform_tools = true;
    support.tool_choice = true;
    support.max_output_tokens = false;
    support.json_output = true;
    support.json_object = true;
    support
};

/// Streams Responses for the account signed in to an `AccountStore`. The turn
/// runtime admits completed replies and authorizes tool dispatch.
pub struct ResponsesProvider {
    client: Arc<ChatGpt>,
    accounts: AccountStore,
    connection: String,
    model: String,
    settings: Settings,
}

impl ResponsesProvider {
    /// Bind to the account currently signed in to `accounts`.
    pub fn new(
        client: ChatGpt,
        accounts: AccountStore,
        model: &str,
        settings: Settings,
    ) -> Result<Self, ProviderError> {
        Self::bind(accounts, model, settings, client.backend, |_, _| {
            Ok(Arc::new(client))
        })
    }

    /// Open an app conversation. Only clients for the same account, backend,
    /// model and chat can pick up that conversation's existing connection.
    pub fn for_chat(
        accounts: AccountStore,
        backend: Backend,
        model: &str,
        chat: &str,
    ) -> Result<Self, ProviderError> {
        let settings = Settings {
            prompt_cache_key: Some(chat.into()),
            protocol: backend.protocol(),
            ..Settings::codex(model)
        };
        Self::bind(accounts, model, settings, backend, |accounts, scope| {
            accounts.clients.get(backend, scope, model, chat)
        })
    }

    fn bind(
        accounts: AccountStore,
        model: &str,
        settings: Settings,
        backend: Backend,
        open: impl FnOnce(&AccountStore, &str) -> Result<Arc<ChatGpt>, Error>,
    ) -> Result<Self, ProviderError> {
        if model.trim().is_empty() {
            return Err(ProviderError::invalid("a Responses model is required"));
        }
        let connection = accounts.scope_for(backend).map_err(account_error)?;
        let client = open(&accounts, &connection)?;
        Ok(Self {
            client,
            accounts,
            connection,
            model: model.into(),
            settings,
        })
    }
}

use syzygy_runtime_contracts::model::{Account, ProviderModel};
use syzygy_runtime_contracts::model::{Body, Codec, EventStream, Prepared};

impl Backend {
    pub fn protocol(self) -> Protocol {
        match self {
            Self::Codex => Protocol::AppServer,
            Self::ChatGpt => Protocol::Standard,
        }
    }
}
pub struct Responses<'a>(pub &'a Settings);
impl Codec for Responses<'_> {
    fn contract(&self) -> Option<WireContract> {
        Some(self.0.protocol.contract())
    }
    fn render(&self, request: &Prepared<'_>, model: &ProviderModel) -> Result<Body, ProviderError> {
        let (binding, payload) = wire::render(
            &model.id,
            &request.binding.account,
            request.history,
            request.options,
            self.0,
        )?;

        let assignments = request.options.presentation.assignment_tools.clone();
        Ok(Body::json(request, payload, move |response| {
            Ok(Box::new(
                ChatGpt::decode(response, binding)?.with_assignments(assignments),
            ))
        }))
    }
}
impl ResponsesProvider {
    fn authorized(&self) -> Result<Access, ProviderError> {
        let access = self.accounts.access(&self.client).map_err(account_error)?;
        if access.scope != self.connection {
            return Err(ProviderError::auth("the signed-in ChatGPT account changed"));
        }
        Ok(access)
    }
}

use syzygy_runtime_contracts::model::WireContract;
impl Transport for ResponsesProvider {
    fn account_usage(
        &self,
    ) -> Result<Vec<syzygy_runtime_contracts::model::AccountMetric>, ProviderError> {
        usage::read(&self.client, || self.authorized())
    }

    fn conversation_scoped(&self) -> bool {
        self.client.backend == Backend::Codex
    }
    fn send(&self, body: Body, account: &Account) -> Result<EventStream, ProviderError> {
        if account.fingerprint != self.connection {
            return Err(ProviderError::auth("the signed-in ChatGPT account changed"));
        }
        if self.client.backend == Backend::Codex {
            let assignments = body.assignment_tools().to_vec();
            body.deliver_json_stream(account, |payload, cancellation, binding| {
                let access = self.authorized()?;
                let stream = self.client.native.stream(
                    &self.client,
                    &access,
                    payload,
                    cancellation,
                    &ProviderBinding {
                        provider: PROVIDER.into(),
                        ..binding.clone()
                    },
                )?;
                Ok(Box::new(stream.with_assignments(assignments)))
            })
        } else {
            body.deliver(account, |payload, cancellation| {
                Ok(self
                    .client
                    .post(&self.authorized()?, payload, cancellation)?)
            })
        }
    }

    fn wire(&self) -> syzygy_runtime_contracts::model::WireKind {
        use syzygy_runtime_contracts::model::WireKind;
        WireKind::OpenAiResponses
    }

    fn model_id(&self) -> Option<&str> {
        Some(&self.model)
    }

    fn connection(&self) -> &str {
        &self.connection
    }

    fn support(&self) -> Support {
        catalog::model(&self.model).support
    }

    fn codec(&self) -> Box<dyn Codec + '_> {
        Box::new(Responses(&self.settings))
    }
}

/// The canonical Responses body before transport framing and continuation. It is
/// rendered without credentials or network access, so a host can record an
/// audit of the request before anything is sent.
pub fn request_body(
    model: &str,
    connection: &str,
    history: &[ModelItem],
    options: &RequestOptions,
    settings: &Settings,
) -> Result<String, ProviderError> {
    catalog::model(model).support.check(options)?;
    let (_, body) = wire::prepare(model, connection, history, options, settings)?;
    Ok(body)
}

/// A missing or unreadable grant needs a new sign-in.
fn account_error(error: Box<dyn StdError + Send + Sync>) -> ProviderError {
    match error.downcast::<Error>() {
        Ok(error) => (*error).into(),
        Err(error) => ProviderError::auth(error.to_string()),
    }
}

/// Public Responses API and resource for Syzygy's ChatGPT sign-in.
pub const API: &str = "https://api.openai.com/v1";

/// Both providers use Responses, with distinct credentials and catalog requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    ChatGpt,
    Codex,
}

impl Backend {
    pub const fn api(self) -> &'static str {
        match self {
            Self::ChatGpt => API,
            Self::Codex => "https://chatgpt.com/backend-api/codex",
        }
    }
}

/// Catalog compatibility version of the captured Codex client.
const CATALOG_CLIENT_VERSION: &str = "0.180.0-alpha.5";
const CLIENT_NAME: &str = concat!("Syzygy/", env!("CARGO_PKG_VERSION"));
const JSON_LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Debug)]
pub enum Error {
    Invalid(&'static str),
    Transport(String),
    Http {
        status: u16,
        code: Option<String>,
        param: Option<String>,
        retry_after: Option<Duration>,
        usage: Option<Box<serde_json::Value>>,
    },
    Provider {
        event: String,
        code: Option<String>,
        retry_after: Option<Duration>,
    },
    Interrupted,
    SignIn(&'static str),
    Reconnect,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) | Self::SignIn(message) => f.write_str(message),
            Self::Transport(cause) => write!(f, "could not communicate with OpenAI: {cause}"),
            Self::Http { status, code, .. } => write!(
                f,
                "OpenAI HTTP {status} ({})",
                code.as_deref().unwrap_or("unknown")
            ),
            Self::Provider { event, code, .. } => write!(
                f,
                "OpenAI {event} ({})",
                code.as_deref().unwrap_or("unknown")
            ),
            Self::Interrupted => f.write_str("Responses stream ended before completion"),
            Self::Reconnect => f.write_str("ChatGPT plan access needs to be renewed"),
        }
    }
}

impl StdError for Error {}

impl From<Error> for ProviderError {
    fn from(error: Error) -> Self {
        match error {
            Error::Http {
                status,
                code,
                param,
                retry_after,
                usage,
            } => {
                let code_name = code.as_deref().unwrap_or("unknown");
                let message = match param {
                    _ if status == 401 && code_name == "no_matching_rule" => {
                        "The selected provider did not accept this sign-in (HTTP 401, no_matching_rule).".into()
                    }
                    Some(path) => {
                        format!("OpenAI refused the request field `{path}` ({code_name})")
                    }
                    None => format!("OpenAI refused the request ({code_name})"),
                };
                let error = match code.as_deref() {
                    // These fail before generation. Native transport has already
                    // invalidated the stale cursor and selected full HTTP replay.
                    Some("previous_response_not_found" | "websocket_connection_limit_reached")
                        if status == 400 =>
                    {
                        Self::disconnected(message).with_status(status)
                    }
                    Some(reason)
                        if finish_outcome(reason)
                            == Some(syzygy_runtime_contracts::model::ProviderOutcome::Filtered) =>
                    {
                        Self::filtered(message).with_status(status)
                    }
                    _ => http_failure(status, retry_after, message),
                };
                match usage {
                    Some(usage) => http_failure_usage(error, &usage),
                    None => error,
                }
            }
            Error::Transport(_) => Self::disconnected(error.to_string()),
            Error::Interrupted => Self::transient(error.to_string()),
            Error::SignIn(_) | Error::Reconnect => Self::auth(error.to_string()),
            Error::Provider {
                ref code,
                retry_after,
                ..
            } => match code.as_deref() {
                // A streaming failure may arrive after HTTP 200, without a
                // status of its own. Only retry known temporary conditions.
                Some("server_is_overloaded" | "server_error" | "rate_limit_exceeded") => Self::new(
                    syzygy_runtime_contracts::model::ErrorKind::Transient { retry_after },
                    error.to_string(),
                ),
                Some(reason)
                    if finish_outcome(reason)
                        == Some(syzygy_runtime_contracts::model::ProviderOutcome::Truncated) =>
                {
                    Self::truncated(error.to_string())
                }
                Some(reason)
                    if finish_outcome(reason)
                        == Some(syzygy_runtime_contracts::model::ProviderOutcome::Filtered) =>
                {
                    Self::filtered(error.to_string())
                }
                _ => Self::rejected(error.to_string()),
            },
            Error::Invalid(message) => Self::invalid(message),
        }
    }
}

pub(crate) fn transport(error: impl fmt::Display) -> Error {
    Error::Transport(error.to_string())
}

/// Request-only authorization. Never serialized or included in errors.
pub(crate) struct Access {
    scope: String,
    token: String,
    workspace: Option<String>,
}

impl Access {
    fn registered(session: &Session) -> Result<Self, Error> {
        Ok(Self {
            scope: session.replay_scope(),
            token: session.bearer()?.to_owned(),
            workspace: None,
        })
    }

    fn headers(&self, backend: Backend) -> Result<header::HeaderMap, Error> {
        if self.workspace.is_some() != (backend == Backend::Codex) {
            return Err(Error::SignIn(
                "The sign-in does not match the selected Responses provider",
            ));
        }
        let mut headers = header::HeaderMap::new();
        let sensitive = |text: &str| {
            let mut value = header::HeaderValue::from_str(text)
                .map_err(|_| Error::SignIn("Invalid ChatGPT account header"))?;
            value.set_sensitive(true);
            Ok::<_, Error>(value)
        };
        headers.insert(
            header::AUTHORIZATION,
            sensitive(&format!("Bearer {}", self.token))?,
        );
        if let Some(id) = &self.workspace {
            headers.insert("chatgpt-account-id", sensitive(id)?);
        }
        Ok(headers)
    }
}

/// The backend is fixed at construction for both model listing and inference.
pub struct ChatGpt {
    backend: Backend,
    native: native::Session,
    http: Client,
    responses: reqwest::Client,
    api: String,
    oauth: auth::Endpoints,
    /// How long to wait for a reply to start, and then for each part of it.
    idle: Duration,
}

impl ChatGpt {
    pub fn new() -> Result<Self, Error> {
        Self::for_backend(Backend::ChatGpt)
    }

    pub fn for_backend(backend: Backend) -> Result<Self, Error> {
        Self::with_idle(backend, Duration::from_secs(300))
    }

    fn with_idle(backend: Backend, idle: Duration) -> Result<Self, Error> {
        Ok(Self {
            backend,
            native: Default::default(),
            responses: syzygy_provider_http::client(Duration::from_secs(15), idle)
                .user_agent(CLIENT_NAME)
                .build()
                .map_err(transport)?,
            http: Client::builder()
                .user_agent(CLIENT_NAME)
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(15))
                .build()
                .map_err(transport)?,
            api: backend.api().into(),
            oauth: auth::Endpoints::openai(),
            idle,
        })
    }

    fn require_registered(&self) -> Result<(), Error> {
        match self.backend {
            Backend::ChatGpt => Ok(()),
            Backend::Codex => Err(Error::SignIn("Codex account is not connected")),
        }
    }

    /// Starts the loopback listener before calling the host's browser launcher.
    /// Keep `host` stable across sign-ins. A returning session pins the account
    /// identity and issued client ID until OpenAI verifies the replacement.
    pub fn sign_in(
        &self,
        host: &HostId,
        returning: Option<&Session>,
        launch: impl FnOnce(&Url) -> std::io::Result<()>,
    ) -> Result<Session, Error> {
        self.require_registered()?;
        auth::sign_in(self, host, returning, launch)
    }

    /// Rotate the selected grant. Hosts must serialize refresh for a stored
    /// account and save the replacement before releasing their storage lock.
    pub fn refresh(&self, session: &mut Session) -> Result<(), Error> {
        self.require_registered()?;
        auth::refresh(self, session)
    }

    /// Return the models this account can select, in the order OpenAI returns.
    /// The account decides which there are; the pinned catalog fills in what
    /// its list leaves out.
    pub fn models(&self, session: &Session) -> Result<Vec<ServedModel>, Error> {
        self.models_for(&Access::registered(session)?)
    }

    fn models_for(&self, access: &Access) -> Result<Vec<ServedModel>, Error> {
        #[derive(serde::Deserialize)]
        struct Models {
            models: Vec<catalog::Entry>,
        }
        let mut request = self
            .http
            .get(format!("{}/models", self.api))
            .headers(access.headers(self.backend)?);
        if self.backend == Backend::Codex {
            request = request.query(&[("client_version", CATALOG_CLIENT_VERSION)]);
        }
        let list: Models = read_json(checked(dispatch(
            request.timeout(Duration::from_secs(30)),
        )?)?)?;
        Ok(list
            .models
            .into_iter()
            .filter(catalog::Entry::listed)
            .map(|entry| entry.completed().served())
            .collect())
    }

    fn post(
        &self,
        access: &Access,
        payload: String,
        cancellation: Option<&syzygy_runtime_contracts::model::Cancellation>,
    ) -> Result<syzygy_provider_http::Response, Error> {
        self.post_with_headers(
            access.headers(self.backend)?,
            payload.into_bytes(),
            cancellation,
        )
    }
    fn post_with_headers(
        &self,
        headers: header::HeaderMap,
        payload: Vec<u8>,
        cancellation: Option<&syzygy_runtime_contracts::model::Cancellation>,
    ) -> Result<syzygy_provider_http::Response, Error> {
        // The idle timeout is per read. The whole exchange has no fixed deadline.
        let response = syzygy_provider_http::send(
            self.responses
                .post(format!("{}/responses", self.api))
                .headers(headers)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "text/event-stream")
                .body(payload),
            cancellation,
        )
        .map_err(transport)?;
        let response = check_status(response.status(), response.headers().clone(), response)?;
        Ok(response)
    }

    fn decode(
        response: syzygy_provider_http::Response,
        binding: ProviderBinding,
    ) -> Result<ResponseStream, Error> {
        let content_type = response.headers().get(header::CONTENT_TYPE);
        let require_created = content_type.is_none();
        if content_type.is_some_and(|value| !value.to_str().is_ok_and(is_event_stream)) {
            return Err(Error::Invalid("OpenAI returned an unexpected content type"));
        }
        Ok(ResponseStream::new(response, binding, require_created))
    }

    #[cfg(test)]
    fn stream(
        &self,
        session: &Session,
        (binding, body): (ProviderBinding, String),
        cancellation: Option<&syzygy_runtime_contracts::model::Cancellation>,
    ) -> Result<ResponseStream, Error> {
        Self::decode(
            self.post(&Access::registered(session)?, body, cancellation)?,
            binding,
        )
    }
}

pub(crate) fn read_json<T: DeserializeOwned>(response: impl Read) -> Result<T, Error> {
    let mut bytes = Vec::new();
    response
        .take(JSON_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(transport)?;
    if bytes.len() as u64 > JSON_LIMIT {
        return Err(Error::Invalid(
            "OpenAI JSON response exceeded its size limit",
        ));
    }
    serde_json::from_slice(&bytes).map_err(|_| Error::Invalid("OpenAI returned invalid JSON"))
}

pub(crate) fn error_code(value: &serde_json::Value) -> Option<String> {
    value
        .as_str()
        .filter(|code| {
            !code.is_empty()
                && code.len() <= 128
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        })
        .map(str::to_owned)
}

pub(crate) fn dispatch(
    request: reqwest::blocking::RequestBuilder,
) -> Result<reqwest::blocking::Response, Error> {
    let (client, request) = request.build_split();
    let request = request.map_err(transport)?;
    syzygy_provider_http::check_destination(request.url()).map_err(transport)?;
    client.execute(request).map_err(transport)
}

fn checked(response: reqwest::blocking::Response) -> Result<reqwest::blocking::Response, Error> {
    check_status(response.status(), response.headers().clone(), response)
}

fn error_param(value: &serde_json::Value) -> Option<String> {
    // Report the parameter path without retaining free-form error messages or input.
    value
        .as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.[]-".contains(&c))
        })
        .map(str::to_owned)
}

fn check_status<T: Read>(
    status: reqwest::StatusCode,
    headers: header::HeaderMap,
    response: T,
) -> Result<T, Error> {
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = retry_after(
        headers
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()),
    );
    let value = read_json::<serde_json::Value>(response).unwrap_or_default();
    let code = error_code(&value["error"]["code"]).or_else(|| error_code(&value["error"]));
    let param = error_param(&value["error"]["param"]);
    let usage = value
        .get("usage")
        .filter(|v| v.is_object())
        .cloned()
        .map(Box::new);
    Err(Error::Http {
        status: status.as_u16(),
        code,
        param,
        retry_after,
        usage,
    })
}

#[cfg(test)]
#[path = "../tests/unit/fixtures.rs"]
mod fixtures;

#[cfg(test)]
#[path = "../tests/unit/chatgpt.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/account_store.rs"]
mod account_store_tests;

#[cfg(test)]
#[path = "../tests/unit/runtime.rs"]
mod runtime_tests;
