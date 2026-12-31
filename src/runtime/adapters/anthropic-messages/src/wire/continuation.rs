//! Retain paused server blocks and combine usage across one logical response.
use super::{ProviderError, Value};
pub(crate) struct Paused {
    body: Value,
    prior: Vec<Value>,
}
impl Paused {
    pub(crate) fn new(body: Value) -> Self {
        Self {
            body,
            prior: Vec::new(),
        }
    }
    pub(crate) fn advance(&mut self, message: &mut Value) -> Result<Option<String>, ProviderError> {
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
            return Ok(Some(self.body.to_string()));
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
