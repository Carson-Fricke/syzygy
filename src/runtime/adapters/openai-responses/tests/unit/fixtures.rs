//! Loopback OAuth and Responses fixtures shared by the adapter tests.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use jsonwebtoken::{Algorithm, EncodingKey, Header as JwtHeader, encode};
use reqwest::{Url, blocking::get};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use syzygy_runtime_contracts::{
    OutputDelta,
    model::{Frame, ModelReply, ProviderError, RequestOptions, Support, Transport},
    session::{SessionMessage, ToolRequest},
};
use syzygy_runtime_engine::{
    Conversation, HostError, Model, Operation, ToolContext, ToolOutcome, ToolSet, ToolSpec,
};
use tiny_http::{Header, Request, Response, Server};

use crate::{Backend, ChatGpt, Session, auth};

pub(crate) const CLIENT: &str = "oaiapp_syzygy_fixture";
pub(crate) const SCOPE: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
pub(crate) const CALLBACK_CODE: &str = "fixture-authorization-code";

/// The research tool the captured exchange calls, as the capture advertises
/// it. It reports trial-7 as passed and counts its runs.
pub(crate) fn research(fixture: &Value, runs: &Arc<AtomicUsize>) -> ToolSet {
    let namespace = &fixture["requests"][0]["tools"][0];
    let function = &namespace["tools"][0];
    let mut tools = ToolSet::new(
        namespace["name"].as_str().unwrap(),
        namespace["description"].as_str().unwrap(),
    );
    let spec = ToolSpec {
        name: function["name"].as_str().unwrap().into(),
        description: function["description"].as_str().unwrap().into(),
        parameters: function["parameters"].clone(),
        operation: Operation::Read,
        strict: function["strict"].as_bool().unwrap_or(false),
    };
    let runs = Arc::clone(runs);
    let read = move |_: &ToolContext, arguments: &Map<String, Value>| {
        assert_eq!(arguments["trial"], "trial-7");
        runs.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutcome::ok(r#"{"passed":true}"#))
    };
    tools.add(spec, read).unwrap();
    tools
}

/// Drives the provider under test through the conversation engine. The model
/// sees each message's plain text, as the captured history shows it, and
/// streamed output is recorded.
pub(crate) struct Host {
    pub(crate) provider: Arc<dyn Transport>,
    pub(crate) tools: Arc<ToolSet>,
    pub(crate) options: RequestOptions,
    pub(crate) deltas: Arc<Mutex<Vec<OutputDelta>>>,
    /// Model requests this host serves before it fails, as a process that
    /// stopped would.
    pub(crate) requests: Option<usize>,
    served: AtomicUsize,
}

impl Host {
    pub(crate) fn new(
        provider: Arc<dyn Transport>,
        tools: ToolSet,
        options: RequestOptions,
    ) -> Self {
        Self {
            provider,
            tools: Arc::new(tools),
            options,
            deltas: Arc::default(),
            requests: None,
            served: AtomicUsize::new(0),
        }
    }

    pub(crate) fn text(&self) -> Vec<String> {
        self.deltas
            .lock()
            .unwrap()
            .iter()
            .map(|delta| delta.text.clone())
            .collect()
    }
}

#[path = "../../../../core/engine/tests/support/host.rs"]
mod scripted;

impl syzygy_runtime_engine::Host for Host {
    fn resources(
        &self,
        conversation: &Conversation,
        _: Option<&syzygy_runtime_engine::configuration::Configuration>,
    ) -> Result<syzygy_runtime_engine::configuration::Resources, HostError> {
        let served = self.served.fetch_add(1, Ordering::SeqCst);
        if self.requests.is_some_and(|limit| served >= limit) {
            return Err("the host process stopped".into());
        }
        scripted::resources(
            conversation,
            Model {
                provider: Arc::new(Recording {
                    inner: Arc::clone(&self.provider),
                    deltas: Arc::clone(&self.deltas),
                }),
                profile: "gpt-5.4".into(),
                options: self.options.clone(),
            },
            Arc::clone(&self.tools),
            None,
        )
    }

    fn render(&self, message: &SessionMessage, _: Option<&ToolRequest>) -> String {
        message.content().text().to_owned()
    }
}

/// The provider, with its streamed output recorded.
struct Recording {
    inner: Arc<dyn Transport>,
    deltas: Arc<Mutex<Vec<OutputDelta>>>,
}

impl Transport for Recording {
    fn model_id(&self) -> Option<&str> {
        self.inner.model_id()
    }
    fn wire(&self) -> syzygy_runtime_contracts::model::WireKind {
        self.inner.wire()
    }

    fn connection(&self) -> &str {
        self.inner.connection()
    }

    fn support(&self) -> Support {
        self.inner.support()
    }

    fn send(
        &self,
        body: syzygy_runtime_contracts::model::Body,
        account: &syzygy_runtime_contracts::model::Account,
    ) -> Result<syzygy_runtime_contracts::model::EventStream, ProviderError> {
        body.frames(account, |history, options| {
            let deltas = Arc::clone(&self.deltas);
            let frames = self.inner.request(history, options)?;
            Ok(Box::new(frames.inspect(move |frame| {
                if let Ok(Frame::Delta(delta)) = frame {
                    deltas.lock().unwrap().push(delta.clone());
                }
            })))
        })
    }
}

/// Drain a response into its streamed deltas and its outcome.
pub(crate) fn drain(
    frames: impl Iterator<Item = Result<Frame, ProviderError>>,
) -> (Vec<OutputDelta>, Result<ModelReply, ProviderError>) {
    let mut deltas = Vec::new();
    for frame in frames {
        match frame {
            Ok(Frame::Delta(delta)) => deltas.push(delta),
            Ok(Frame::Completed(reply)) => return (deltas, Ok(reply)),
            Err(error) => return (deltas, Err(error)),
        }
    }
    let ended = ProviderError::transient("stream ended without a reply");
    (deltas, Err(ended))
}

pub(crate) fn loopback_client(address: impl std::fmt::Display, backend: Backend) -> ChatGpt {
    let mut client = ChatGpt::for_backend(backend).unwrap();
    let issuer = format!("http://{address}");
    // Replace only the origin so an incorrect production path fails these tests.
    let api = Url::parse(&client.api).unwrap();
    client.api = format!("{issuer}{}", api.path());
    client.oauth = auth::Endpoints {
        authorize: format!("{issuer}/authorize"),
        token: format!("{issuer}/oauth/token"),
        jwks: format!("{issuer}/jwks"),
        issuer,
    };
    client
}

pub(crate) fn local_client(server: &Server) -> ChatGpt {
    loopback_client(server.server_addr(), Backend::ChatGpt)
}

fn browser_query(url: &Url) -> HashMap<String, String> {
    let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(query["client_id"], "dynamic_agent_client");
    assert_eq!(query["agent_name_hint"], "Syzygy");
    assert_eq!(query["scope"], SCOPE);
    assert_eq!(query["resource"], "https://api.openai.com/v1");
    assert_eq!(query["code_challenge_method"], "S256");
    assert!(query["ext_agent_host_id"].starts_with("urn:uuid:"));
    assert!(query["redirect_uri"].starts_with("http://127.0.0.1:"));
    assert!(query["redirect_uri"].ends_with("/auth/callback"));
    query
}

pub(crate) fn callback(
    url: &Url,
    state: &Mutex<Option<HashMap<String, String>>>,
    send_bad_state: bool,
    client_id: &str,
    status: u16,
) {
    let query = browser_query(url);
    let mut redirect = Url::parse(&query["redirect_uri"]).unwrap();
    let state_value = query["state"].clone();
    *state.lock().unwrap() = Some(query);
    let client_id = client_id.to_owned();
    thread::spawn(move || {
        if send_bad_state {
            let mut invalid = redirect.clone();
            invalid.query_pairs_mut().append_pair("state", "invalid");
            assert_eq!(get(invalid).unwrap().status(), 400);
        }
        redirect
            .query_pairs_mut()
            .append_pair("state", &state_value)
            .append_pair("client_id", &client_id)
            .append_pair("code", CALLBACK_CODE);
        assert_eq!(get(redirect).unwrap().status(), status);
    });
}

pub(crate) fn grant(
    server: &Server,
    state: &Mutex<Option<HashMap<String, String>>>,
    issuer: &str,
    mode: &str,
    missing_scope: bool,
) {
    let mut request = next(server, "POST", "/oauth/token");
    let mut raw = String::new();
    request.as_reader().read_to_string(&mut raw).unwrap();
    let mut url = Url::parse("http://127.0.0.1").unwrap();
    url.set_query(Some(&raw));
    let form: HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(form["client_id"], CLIENT);
    assert_eq!(form["resource"], "https://api.openai.com/v1");
    let state = state.lock().unwrap();
    let query = state.as_ref().unwrap();
    let key: Value = serde_json::from_str(include_str!("../oauth_test_key.json")).unwrap();
    let refresh = mode == "refresh";
    if refresh {
        assert_eq!(form["grant_type"], "refresh_token");
        assert_eq!(form["refresh_token"], "fixture-refresh");
        assert!(!form.contains_key("scope"));
    } else {
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["code"], CALLBACK_CODE);
        assert_eq!(form["redirect_uri"], query["redirect_uri"]);
        assert_eq!(
            URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes())),
            query["code_challenge"]
        );
    }
    let mut header = JwtHeader::new(Algorithm::RS256);
    header.kid = Some("syzygy-test".into());
    let expiry = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 120;
    let nonce = if mode == "wrong_nonce" {
        "invalid"
    } else {
        &query["nonce"]
    };
    let claims = json!({"iss": issuer, "aud": CLIENT, "sub": "fixture-account",
        "email": "fixture@example.invalid", "exp": expiry, "nonce": nonce});
    let der = STANDARD
        .decode(key["pkcs1_base64"].as_str().unwrap())
        .unwrap();
    let id_token = encode(&header, &claims, &EncodingKey::from_rsa_der(&der)).unwrap();
    let scope = if missing_scope {
        "openid profile email offline_access"
    } else {
        SCOPE
    };
    reply_json(
        request,
        &json!({
            "token_type": "Bearer", "id_token": id_token, "scope": scope,
            "access_token": if refresh { "fixture-access-renewed" } else { "fixture-access" },
            "refresh_token": if refresh { "fixture-refresh-renewed" } else { "fixture-refresh" },
            "expires_in": if refresh { 3600 } else { 30 }
        }),
    );
    if !missing_scope {
        reply_json(next(server, "GET", "/jwks"), &json!({"keys": [key["jwk"]]}));
    }
}

pub(crate) fn fixture_session() -> Session {
    serde_json::from_value(json!({
        "host": "d42b9d37-1907-43ef-8f50-7cb67eb0d00a",
        "client_id": CLIENT, "subject": "sample", "email": null,
        "id_token": "", "access_token": "", "refresh_token": "",
        "scope": SCOPE, "expires_at": 0
    }))
    .unwrap()
}

pub(crate) fn next(server: &Server, method: &str, path: &str) -> Request {
    let request = server
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
        .expect("missing HTTP request");
    assert_eq!(request.method().as_str(), method);
    assert_eq!(request.url(), path);
    request
}

pub(crate) fn expect_bearer(request: &mut Request, expected: &str) {
    let header = request
        .headers()
        .iter()
        .find(|header| header.field.equiv("authorization"))
        .unwrap();
    assert_eq!(header.value.as_str(), format!("Bearer {expected}"));
}

pub(crate) fn reply_json(request: Request, value: &Value) {
    request
        .respond(
            Response::from_string(value.to_string())
                .with_header(Header::from_bytes("Content-Type", "application/json").unwrap()),
        )
        .unwrap();
}

pub(crate) fn reply_sse(request: Request, events: &[Value]) {
    request
        .respond(
            Response::from_string(sse(events))
                .with_header(Header::from_bytes("Content-Type", "text/event-stream").unwrap()),
        )
        .unwrap();
}

pub(crate) fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}
