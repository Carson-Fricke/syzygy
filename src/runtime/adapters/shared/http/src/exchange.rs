//! One exchange binds an encoded request, its tool catalog and the stream
//! reader to the same provider, account and model. Credentials stay in the transport.
use crate::{Response, deliver};
use syzygy_runtime_contracts::model::{
    Account, Cancellation, FrameStream, ModelItem, Placement, Provider, ProviderBinding,
    ProviderError, ProviderModel, RequestOptions, Support, WireKind, checked_stream,
};

pub struct Prepared<'a> {
    pub history: &'a [ModelItem],
    pub options: &'a RequestOptions,
    pub binding: &'a ProviderBinding,
}

pub trait Codec: Send + Sync {
    fn render(&self, request: &Prepared<'_>, model: &ProviderModel) -> Result<Body, ProviderError>;
    fn read(&self, stream: EventStream, binding: &ProviderBinding) -> Reply {
        if binding != &stream.binding {
            return Err(ProviderError::auth("response binding changed"));
        }
        (stream.decode)(stream.response)
    }
}

pub trait Transport: Send + Sync {
    fn send(&self, body: Body, account: &Account) -> Result<EventStream, ProviderError>;
}

pub type Reply = Result<FrameStream, ProviderError>;
type Decode = Box<dyn FnOnce(Response) -> Reply + Send>;

pub struct Body {
    pub payload: String,
    binding: ProviderBinding,
    cancellation: Option<Cancellation>,
    decode: Decode,
}
pub struct EventStream {
    binding: ProviderBinding,
    response: Response,
    decode: Decode,
}
impl Body {
    pub fn new(
        request: &Prepared<'_>,
        payload: String,
        decode: impl FnOnce(Response) -> Reply + Send + 'static,
    ) -> Self {
        Self {
            payload,
            binding: request.binding.clone(),
            cancellation: request.options.cancellation.clone(),
            decode: Box::new(decode),
        }
    }
    pub fn deliver(
        self,
        account: &Account,
        send: impl FnOnce(String, Option<&Cancellation>) -> Result<Response, ProviderError>,
    ) -> Result<EventStream, ProviderError> {
        if self.binding.provider != account.provider || self.binding.account != account.fingerprint
        {
            return Err(ProviderError::auth("request account changed"));
        }
        let response = send(self.payload, self.cancellation.as_ref())?;
        Ok(EventStream {
            binding: self.binding,
            response,
            decode: self.decode,
        })
    }
}

/// An authenticated client with fixed endpoint, headers and credential scope.
pub struct KeyTransport<'a> {
    pub client: &'a reqwest::Client,
    pub endpoint: &'a reqwest::Url,
    pub label: &'a str,
    pub fingerprint: &'a str,
}
impl Transport for KeyTransport<'_> {
    fn send(&self, body: Body, account: &Account) -> Result<EventStream, ProviderError> {
        if account.fingerprint != self.fingerprint {
            return Err(ProviderError::auth("API key changed"));
        }
        body.deliver(account, |payload, cancel| {
            deliver(
                || {
                    self.client
                        .post(self.endpoint.clone())
                        .body(payload.clone())
                },
                cancel,
                self.label,
            )
        })
    }
}

pub fn exchange(
    provider: &dyn Provider,
    codec: &dyn Codec,
    transport: &dyn Transport,
    history: &[ModelItem],
    options: &RequestOptions,
) -> Reply {
    let capabilities = provider.capabilities();
    capabilities.check(options)?;
    let binding = provider.binding("");
    let request = Prepared {
        history,
        options,
        binding: &binding,
    };
    let wire = provider.wire();
    // A direct adapter request has no agent catalog. Its codec and capability
    // checks still apply, and the row cannot change the account or wire.
    let direct;
    let model = if let Some(row) = options.provider_model.as_deref() {
        row
    } else {
        direct = ProviderModel {
            id: binding.model_id.clone(),
            model: binding.model_id.clone(),
            wire: wire.clone(),
            support: Support {
                freeform_tools: capabilities.custom_tools,
                prompt: if wire == WireKind::OpenAiResponses {
                    Placement::FirstMessage
                } else {
                    Placement::Instructions
                },
                context_management: wire == WireKind::AnthropicMessages,
                reasoning: vec![],
                provider_tools: vec![],
                provider_typed_tools: vec![],
                media: vec![],
            },
        };
        &direct
    };
    if model.id != binding.model_id || model.wire != wire {
        return Err(ProviderError::invalid("admitted model or wire changed"));
    }
    let body = codec.render(&request, model)?;
    let account = Account {
        provider: binding.provider.clone(),
        fingerprint: binding.account.clone(),
    };
    let stream = transport.send(body, &account)?;
    Ok(checked_stream(history, codec.read(stream, &binding)?))
}
