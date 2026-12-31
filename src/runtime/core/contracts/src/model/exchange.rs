//! The single render, send and read boundary. Only the transport owns credentials.
use super::{
    Account, Cancellation, FrameStream, ModelItem, ProviderBinding, ProviderError, ProviderModel,
    RequestOptions, Support, WireKind, provider::checked_request,
};
use std::io::Read;

pub struct Response {
    status: http::StatusCode,
    headers: http::HeaderMap,
    reader: Box<dyn Read + Send>,
}
impl Response {
    pub fn new(
        status: http::StatusCode,
        headers: http::HeaderMap,
        reader: impl Read + Send + 'static,
    ) -> Self {
        Self {
            status,
            headers,
            reader: Box::new(reader),
        }
    }
    pub fn status(&self) -> http::StatusCode {
        self.status
    }
    pub fn headers(&self) -> &http::HeaderMap {
        &self.headers
    }
}
impl Read for Response {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        self.reader.read(out)
    }
}
pub struct Prepared<'a> {
    pub history: &'a [ModelItem],
    pub options: &'a RequestOptions,
    pub binding: &'a ProviderBinding,
}

pub trait Codec: Send + Sync {
    /// The convention implemented by this codec. Opaque sessions have no native replay.
    fn contract(&self) -> Option<super::WireContract>;
    fn render(&self, request: &Prepared<'_>, model: &ProviderModel) -> Result<Body, ProviderError>;
    fn read(&self, stream: EventStream, binding: &ProviderBinding) -> Reply {
        if binding != &stream.binding {
            return Err(ProviderError::auth("response binding changed"));
        }
        (stream.decode)()
    }
}

pub type Reply = Result<FrameStream, ProviderError>;
type Decode = Box<dyn FnOnce(Response) -> Reply + Send>;

pub enum Body {
    Encoded(Encoded),
    Json(Encoded<serde_json::Value>),
    Session(Box<(ProviderBinding, Vec<ModelItem>, RequestOptions)>),
}
pub struct Encoded<T = String> {
    pub payload: T,
    binding: ProviderBinding,
    cancellation: Option<Cancellation>,
    decode: Decode,
    assignment_tools: Vec<super::AssignmentTool>,
}
pub struct EventStream {
    binding: ProviderBinding,
    decode: Box<dyn FnOnce() -> Reply + Send>,
}
impl<T> Encoded<T> {
    fn new(
        request: &Prepared<'_>,
        payload: T,
        decode: impl FnOnce(Response) -> Reply + Send + 'static,
    ) -> Self {
        Self {
            payload,
            binding: request.binding.clone(),
            cancellation: request.options.cancellation.clone(),
            decode: Box::new(decode),
            assignment_tools: request.options.presentation.assignment_tools.clone(),
        }
    }
    fn checked(self, account: &Account) -> Result<Self, ProviderError> {
        if self.binding.provider != account.provider || self.binding.account != account.fingerprint
        {
            return Err(ProviderError::auth("request account changed"));
        }
        Ok(self)
    }
    fn deliver_stream(
        self,
        send: impl FnOnce(T, Option<&Cancellation>, &ProviderBinding) -> Reply,
    ) -> Result<EventStream, ProviderError> {
        let frames = send(self.payload, self.cancellation.as_ref(), &self.binding)?;
        Ok(EventStream {
            binding: self.binding,
            decode: Box::new(move || Ok(frames)),
        })
    }
}
impl Body {
    /// Local decoder settings shared by framed and HTTP responses. Never sent on the wire.
    pub fn assignment_tools(&self) -> &[super::AssignmentTool] {
        match self {
            Self::Json(body) => &body.assignment_tools,
            Self::Encoded(body) => &body.assignment_tools,
            Self::Session(session) => &session.2.presentation.assignment_tools,
        }
    }
    pub fn new(
        request: &Prepared<'_>,
        payload: String,
        decode: impl FnOnce(Response) -> Reply + Send + 'static,
    ) -> Self {
        Self::Encoded(Encoded::new(request, payload, decode))
    }
    /// Keep a rendered JSON tree intact until the transport chooses its
    /// framing. HTTP still receives the same serialized request bytes.
    pub fn json(
        request: &Prepared<'_>,
        payload: serde_json::Value,
        decode: impl FnOnce(Response) -> Reply + Send + 'static,
    ) -> Self {
        Self::Json(Encoded::new(request, payload, decode))
    }
    /// A host session accepts logical items directly and yields model frames.
    pub fn frames(
        self,
        account: &Account,
        send: impl FnOnce(&[ModelItem], &RequestOptions) -> Reply,
    ) -> Result<EventStream, ProviderError> {
        let Self::Session(request) = self else {
            return Err(ProviderError::invalid("expected session body"));
        };
        let (binding, history, options) = *request;
        if binding.provider != account.provider || binding.account != account.fingerprint {
            return Err(ProviderError::auth("session account changed"));
        }
        let frames = send(&history, &options)?;
        Ok(EventStream {
            binding,
            decode: Box::new(move || Ok(frames)),
        })
    }
    pub fn deliver(
        self,
        account: &Account,
        send: impl FnOnce(String, Option<&Cancellation>) -> Result<Response, ProviderError>,
    ) -> Result<EventStream, ProviderError> {
        let encoded = self.encoded(account)?;
        let response = send(encoded.payload, encoded.cancellation.as_ref())?;
        Ok(EventStream {
            binding: encoded.binding,
            decode: Box::new(move || (encoded.decode)(response)),
        })
    }

    /// A framed transport such as a WebSocket consumes the same rendered
    /// request and account checks, but has no HTTP response reader.
    pub fn deliver_json_stream(
        self,
        account: &Account,
        send: impl FnOnce(serde_json::Value, Option<&Cancellation>, &ProviderBinding) -> Reply,
    ) -> Result<EventStream, ProviderError> {
        let Self::Json(encoded) = self else {
            return Err(ProviderError::invalid("expected JSON body"));
        };
        encoded.checked(account)?.deliver_stream(send)
    }

    fn encoded(self, account: &Account) -> Result<Encoded, ProviderError> {
        let encoded = match self {
            Self::Encoded(encoded) => encoded,
            Self::Json(json) => Encoded {
                payload: json.payload.to_string(),
                binding: json.binding,
                cancellation: json.cancellation,
                assignment_tools: json.assignment_tools,
                decode: json.decode,
            },
            Self::Session(_) => return Err(ProviderError::invalid("expected encoded body")),
        };
        encoded.checked(account)
    }
}

/// A session host or test double that accepts canonical requests directly.
pub struct SessionCodec(pub Option<super::WireContract>);
impl Codec for SessionCodec {
    fn contract(&self) -> Option<super::WireContract> {
        self.0.clone()
    }
    fn render(&self, request: &Prepared<'_>, _: &ProviderModel) -> Result<Body, ProviderError> {
        Ok(Body::Session(Box::new((
            request.binding.clone(),
            request.history.to_vec(),
            request.options.clone(),
        ))))
    }
}
pub trait Transport: Send + Sync {
    /// Optional read-only account lookup. A host may request this explicitly
    /// outside generation. Empty means no account metrics are available.
    fn account_usage(&self) -> Result<Vec<super::AccountMetric>, ProviderError> {
        Ok(Vec::new())
    }

    /// Providers with connection-local continuation state must be opened per conversation.
    fn conversation_scoped(&self) -> bool {
        false
    }
    fn connection(&self) -> &str;
    fn wire(&self) -> WireKind {
        WireKind::Other("session".into())
    }
    fn support(&self) -> Support;
    /// Sessions can be opaque. A transport fixed to a model must match the admitted row.
    fn model_id(&self) -> Option<&str> {
        None
    }
    /// Constructing a codec and inspecting its contract never performs I/O.
    fn codec(&self) -> Box<dyn Codec + '_> {
        Box::new(SessionCodec(None))
    }
    /// Uploads and other side effects run only after contract and grant checks.
    fn prepare(&self, _request: &Prepared<'_>) -> Result<(), ProviderError> {
        Ok(())
    }
    fn send(&self, body: Body, account: &Account) -> Result<EventStream, ProviderError>;
    fn audit(&self, _: &[ModelItem], _: &RequestOptions) -> Option<serde_json::Value> {
        None
    }
    /// Direct clients without an agent use the same codec boundary.
    fn request(&self, history: &[ModelItem], options: &RequestOptions) -> Reply {
        let id = self.model_id().unwrap_or("session");
        let direct;
        let row = if let Some(row) = options.provider_model.as_deref() {
            row
        } else {
            direct = ProviderModel {
                model: id.into(),
                id: id.into(),
                wire: self.wire(),
                contract: self.codec().contract(),
                support: self.support(),
            };
            &direct
        };
        let binding = ProviderBinding {
            provider: "direct".into(),
            account: self.connection().into(),
            model_id: row.id.clone(),
        };
        dispatch(
            self,
            &Prepared {
                history,
                options,
                binding: &binding,
            },
            row,
        )
    }
}
pub fn dispatch<T: Transport + ?Sized>(
    transport: &T,
    request: &Prepared<'_>,
    row: &ProviderModel,
) -> Reply {
    let binding = request.binding;
    let codec = transport.codec();
    if row.id != binding.model_id
        || transport.model_id().is_some_and(|id| id != row.id)
        || row.wire != transport.wire()
        || !super::WireContract::accepts(codec.contract().as_ref(), row.contract.as_ref())
        || binding.account != transport.connection()
    {
        return Err(ProviderError::invalid("admitted binding or wire changed"));
    }
    row.support.check(request.options)?;
    let account = binding.account();
    transport.prepare(request)?;
    let body = codec.render(request, row)?;
    let stream = transport.send(body, &account)?;
    Ok(checked_request(
        request.history,
        request.options,
        codec.read(stream, binding)?,
    ))
}
