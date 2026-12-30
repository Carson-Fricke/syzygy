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
    pub(super) body: Value,
    pub(super) prior: Vec<Value>,
}

impl Continuation {
    pub(super) fn next(&mut self, message: &mut Value) -> Result<Option<Response>, ProviderError> {
        if message["stop_reason"] == "pause_turn" {
            if self.prior.len() >= 4 {
                return Err(ProviderError::truncated(
                    "Claude server tool continuation limit reached",
                ));
            }
            let blocks = message["content"]
                .as_array()
                .ok_or_else(|| ProviderError::invalid("Missing paused content"))?;
            if blocks.is_empty() || blocks.iter().any(|block| block["type"] == "tool_use") {
                return Err(ProviderError::invalid("Unexpected paused client tool call"));
            }
            let messages = self.body["messages"]
                .as_array_mut()
                .ok_or_else(|| ProviderError::invalid("Missing Claude messages"))?;
            messages.push(serde_json::json!({"role":"assistant","content":blocks}));
            if let Some(id) = message["container"]["id"].as_str() {
                self.body["container"] = id.into();
            }
            self.prior.push(message.take());
            let response = (self.post)(self.body.to_string(), self.cancellation.as_ref())?;
            return validate_stream(response).map(Some);
        }
        if !self.prior.is_empty() {
            let mut blocks = Vec::new();
            for prior in self.prior.drain(..) {
                blocks.extend(prior["content"].as_array().into_iter().flatten().cloned());
                for (key, value) in prior["usage"].as_object().into_iter().flatten() {
                    if let Some(n) = value.as_u64() {
                        message["usage"][key] = message["usage"][key]
                            .as_u64()
                            .unwrap_or_default()
                            .saturating_add(n)
                            .into();
                    }
                }
            }
            blocks.append(
                message["content"]
                    .as_array_mut()
                    .ok_or_else(|| ProviderError::invalid("Missing continuation content"))?,
            );
            message["content"] = blocks.into();
        }
        Ok(None)
    }
}
