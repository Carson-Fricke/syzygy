//! Assemble one native Messages response from its stream events.

use serde_json::{Value, json};
use syzygy_runtime_contracts::{
    OutputChannel, OutputDelta,
    model::{ErrorKind, ProviderError},
};

/// The longest error detail a failure message keeps.
const DETAIL_LIMIT: usize = 500;

fn invalid(message: &str) -> ProviderError {
    ProviderError::invalid(message)
}

/// What one stream event produced.
pub(crate) enum Step {
    Nothing,
    Delta(OutputDelta),
    /// The finished native message, before its stop reason is judged.
    Message(Value),
}

/// The native assistant message as its events arrive: the message from
/// `message_start`, each content block as it opens and fills, and the stop
/// reason and usage from `message_delta`.
#[derive(Default)]
pub(crate) struct Assembler {
    message: Value,
    content: Vec<Value>,
    /// The open tool call's input, as it streams.
    input: String,
    open: bool,
}

impl Assembler {
    /// Apply one stream event. Events of unknown types are skipped, as the
    /// API asks of clients.
    pub(crate) fn push(&mut self, event: &Value) -> Result<Step, ProviderError> {
        let started = !self.message.is_null();
        let index = event["index"]
            .as_u64()
            .and_then(|index| usize::try_from(index).ok());
        // Blocks arrive one at a time, in order, so the open block is last.
        let at_open = self.open && index.is_some() && index == self.content.len().checked_sub(1);
        match event["type"].as_str() {
            Some("message_start") if !started => self.start(&event["message"])?,
            Some("content_block_start")
                if started && !self.open && index == Some(self.content.len()) =>
            {
                let block = &event["content_block"];
                if block["type"].as_str().is_none() {
                    return Err(invalid("Anthropic sent an unreadable content block"));
                }
                self.content.push(block.clone());
                self.input.clear();
                self.open = true;
            }
            Some("content_block_delta") if at_open => return self.delta(&event["delta"]),
            Some("content_block_stop") if at_open => self.stop()?,
            Some("message_delta") if started && !self.open => {
                // The stop reason and its details. The message's identity
                // and content are not the delta's to change.
                let fields = event["delta"].as_object().into_iter().flatten();
                for (key, value) in fields {
                    if !matches!(key.as_str(), "id" | "type" | "role" | "content" | "usage") {
                        self.message[key] = value.clone();
                    }
                }
                self.usage(&event["usage"]);
                if let Some(changes) = event.get("input_transformations") {
                    self.message["input_transformations"] = changes.clone();
                }
            }
            Some("message_stop") if started && !self.open => {
                let mut message = std::mem::take(&mut self.message);
                message["content"] = std::mem::take(&mut self.content).into();
                return Ok(Step::Message(message));
            }
            Some("error") => return Err(stream_error(&event["error"])),
            Some(
                "message_start"
                | "content_block_start"
                | "content_block_delta"
                | "content_block_stop"
                | "message_delta"
                | "message_stop",
            ) => return Err(invalid("incomplete or out-of-order Anthropic stream")),
            _ => {}
        }
        Ok(Step::Nothing)
    }

    /// The message so far, for a failure's evidence. Null before it started.
    pub(crate) fn partial(&self) -> Value {
        let mut message = self.message.clone();
        if !message.is_null() {
            message["content"] = self.content.clone().into();
        }
        message
    }

    fn start(&mut self, message: &Value) -> Result<(), ProviderError> {
        if message["role"] != "assistant" || message["id"].as_str().is_none_or(str::is_empty) {
            return Err(invalid("missing Claude message identity"));
        }
        let mut message = message.clone();
        // Only a message_delta establishes why the message stopped.
        message["stop_reason"] = Value::Null;
        self.content = message["content"].as_array().cloned().unwrap_or_default();
        self.message = message;
        Ok(())
    }

    /// Add a delta to the open block. Readable text and thinking are also
    /// yielded as output.
    fn delta(&mut self, delta: &Value) -> Result<Step, ProviderError> {
        let block = self.content.last_mut().expect("an open block");
        let (kind, field, channel) = match delta["type"].as_str() {
            Some("text_delta") => ("text", "text", Some(OutputChannel::Text)),
            Some("thinking_delta") => ("thinking", "thinking", Some(OutputChannel::Reasoning)),
            Some("signature_delta") => ("thinking", "signature", None),
            Some("input_json_delta") => ("tool_use", "partial_json", None),
            Some("citations_delta") => ("text", "citation", None),
            _ => return Err(invalid("Anthropic sent an unsupported delta")),
        };
        if block["type"] != kind && !(kind == "tool_use" && block["type"] == "server_tool_use") {
            return Err(invalid("an Anthropic delta does not fit its content block"));
        }
        if field == "citation" {
            match &mut block["citations"] {
                Value::Array(citations) => citations.push(delta["citation"].clone()),
                other => *other = json!([delta["citation"]]),
            }
            return Ok(Step::Nothing);
        }
        let piece = delta[field]
            .as_str()
            .ok_or_else(|| invalid("Anthropic sent an unreadable delta"))?;
        if field == "partial_json" {
            self.input.push_str(piece);
            return Ok(Step::Nothing);
        }
        match &mut block[field] {
            Value::String(text) => text.push_str(piece),
            other => *other = piece.into(),
        }
        Ok(match channel {
            Some(channel) if !piece.is_empty() => Step::Delta(OutputDelta {
                channel,
                text: piece.to_owned(),
            }),
            _ => Step::Nothing,
        })
    }

    /// Close the open block. A tool call's streamed input replaces the empty
    /// input it opened with.
    fn stop(&mut self) -> Result<(), ProviderError> {
        self.open = false;
        let block = self.content.last_mut().expect("the block that stopped");
        if matches!(block["type"].as_str(), Some("tool_use" | "server_tool_use"))
            && !self.input.is_empty()
        {
            let input: Value = serde_json::from_str(&self.input)
                .map_err(|_| invalid("Claude sent unreadable tool input"))?;
            if !input.is_object() {
                return Err(invalid("Claude sent tool input that is not an object"));
            }
            block["input"] = input;
            self.input.clear();
        }
        Ok(())
    }

    /// Usage arrives cumulatively: later counts replace earlier ones.
    fn usage(&mut self, update: &Value) {
        let Some(fields) = update.as_object() else {
            return;
        };
        let counts = fields
            .iter()
            .filter(|(_, value)| !value.is_null())
            .map(|(key, value)| (key.clone(), value.clone()));
        match &mut self.message["usage"] {
            Value::Object(usage) => usage.extend(counts),
            other => *other = Value::Object(counts.collect()),
        }
    }
}

/// An error Anthropic reported inside a stream that had started.
fn stream_error(error: &Value) -> ProviderError {
    let kind = error["type"].as_str().unwrap_or("error");
    let detail: String = error["message"]
        .as_str()
        .unwrap_or("no details")
        .chars()
        .take(DETAIL_LIMIT)
        .collect();
    let message = format!("Anthropic stopped the response ({kind}): {detail}");
    let kind = match kind {
        "overloaded_error" | "api_error" | "rate_limit_error" | "timeout_error" => {
            ErrorKind::Transient { retry_after: None }
        }
        "authentication_error" | "permission_error" | "billing_error" => ErrorKind::Auth,
        _ => ErrorKind::Rejected,
    };
    ProviderError::new(kind, message)
}
