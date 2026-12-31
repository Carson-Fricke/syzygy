//! Continue a paused server tool loop inside one logical reply.
use super::*;

pub(super) fn validate_stream(response: Response) -> Result<Response, ProviderError> {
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

    Ok(response)
}
impl Claude {
    pub(super) fn post(
        &self,
        payload: String,
        cancellation: Option<&Cancellation>,
    ) -> Result<Response, ProviderError> {
        let client = match &self.auth {
            Authentication::ApiKey { http, .. } => http.clone(),
            Authentication::Subscription(subscription) => {
                let token = subscription.bearer()?;
                self.subscription_client(&token, false)?
            }
        };
        deliver(
            || client.post(self.endpoint.clone()).body(payload.clone()),
            cancellation,
            LABEL,
        )
    }
}

pub(super) type Post = std::sync::Arc<
    dyn Fn(String, Option<&Cancellation>) -> Result<Response, ProviderError> + Send + Sync,
>;

pub(super) struct Continuation {
    pub(super) post: Post,
    pub(super) cancellation: Option<Cancellation>,
    pub(super) paused: wire::Paused,
}

impl Continuation {
    pub(super) fn next(&mut self, message: &mut Value) -> Result<Option<Response>, ProviderError> {
        let Some(body) = self.paused.advance(message)? else {
            return Ok(None);
        };
        let response = (self.post)(body, self.cancellation.as_ref())?;
        validate_stream(response).map(Some)
    }
}
