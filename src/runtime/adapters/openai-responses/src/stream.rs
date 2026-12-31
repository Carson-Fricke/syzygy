//! Decode completed Responses items separately from visible output deltas.

use std::{collections::BTreeMap, io::Read};

use serde_json::{Map, Value};
use syzygy_provider_projection::{SseDecoder, token_usage};
use syzygy_runtime_contracts::{
    OutputChannel, OutputDelta,
    model::{Frame, ModelReply, ProviderError},
};

use crate::{Error, error_code};
use syzygy_runtime_contracts::model::ProviderBinding;

pub(crate) const STREAM_LIMIT: usize = 32 * 1024 * 1024;
/// Streamed item fields that the terminal output must repeat unchanged.
const ITEM_FIELDS: [&str; 7] = [
    "type",
    "id",
    "call_id",
    "name",
    "namespace",
    "arguments",
    "input",
];

/// Frames read lazily from one HTTP response. Dropping it closes the response.
pub(crate) struct ResponseStream {
    source: Box<dyn Read + Send>,
    socket: Option<Box<crate::native::Exchange>>,
    decoder: SseDecoder,
    items: BTreeMap<u64, Value>,
    response_id: Option<String>,
    usage: Option<Value>,
    size: usize,
    eof: bool,
    require_created: bool,
    assignments: Vec<syzygy_runtime_contracts::model::AssignmentTool>,
    binding: ProviderBinding,
    done: bool,
}

impl Iterator for ResponseStream {
    type Item = Result<Frame, ProviderError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let frame = self.read_frame();
        self.done = !matches!(frame, Ok(Frame::Delta(_)));
        Some(frame.map_err(|error| self.failure(error)))
    }
}

impl ResponseStream {
    pub(crate) fn new(
        source: impl Read + Send + 'static,
        binding: ProviderBinding,
        require_created: bool,
    ) -> Self {
        Self {
            source: Box::new(source),
            socket: None,
            decoder: SseDecoder::default(),
            items: BTreeMap::new(),
            response_id: None,
            usage: None,
            size: 0,
            eof: false,
            require_created,
            assignments: Vec::new(),
            binding,
            done: false,
        }
    }

    pub(crate) fn with_assignments(
        mut self,
        assignments: Vec<syzygy_runtime_contracts::model::AssignmentTool>,
    ) -> Self {
        self.assignments = assignments;
        self
    }
    pub(crate) fn websocket(exchange: crate::native::Exchange, binding: ProviderBinding) -> Self {
        let mut stream = Self::new(std::io::empty(), binding, false);
        stream.socket = Some(Box::new(exchange));
        stream
    }
    /// Decode a non-generating response with the usual item, status and ID
    /// checks. The connection stays with its caller until generation settles.
    pub(crate) fn prewarm(
        ws: &mut crate::native::Exchange,
        binding: &ProviderBinding,
    ) -> Result<String, Error> {
        let mut decoder = Self::new(std::io::empty(), binding.clone(), false);
        loop {
            match decoder.interpret(&ws.event()?)? {
                None => continue,
                Some(Frame::Completed(reply))
                    if crate::wire::native_output(binding, &reply)?.is_empty() =>
                {
                    return Ok(reply.id);
                }
                Some(_) => return Err(Error::Invalid("Generation during WebSocket prewarm")),
            }
        }
    }

    fn failure(&mut self, error: Error) -> ProviderError {
        let mut fields = Map::new();
        if let Some(id) = self.response_id.take() {
            fields.insert("id".into(), id.into());
        }
        if let Error::Provider { event, code, .. } = &error {
            fields.insert("event".into(), event.as_str().into());
            if let Some(code) = code {
                fields.insert("code".into(), code.as_str().into());
            }
        }
        let mut error = ProviderError::from(error);
        if let Some(usage) = self.usage.take() {
            error = error.with_usage(token_usage(&usage));
            fields.insert("usage".into(), usage);
        }
        if !fields.is_empty() {
            error = error.with_evidence(fields.into());
        }
        error
    }

    fn read_frame(&mut self) -> Result<Frame, Error> {
        loop {
            let event = self.next_event()?;
            if let Some(frame) = self.interpret(&event)? {
                return Ok(frame);
            }
        }
    }

    fn next_event(&mut self) -> Result<Value, Error> {
        if let Some(ws) = &mut self.socket {
            return ws.event();
        }
        let invalid = |_| Error::Invalid("invalid Responses SSE frame");
        loop {
            if let Some(data) = self.decoder.next_event(self.eof).map_err(invalid)? {
                return serde_json::from_str(&data)
                    .map_err(|_| Error::Invalid("invalid Responses event JSON"));
            }
            if self.eof {
                return Err(Error::Interrupted);
            }
            let mut buffer = [0; 8192];
            let count = self
                .source
                .read(&mut buffer)
                .map_err(|_| Error::Transport("the Responses stream broke off".into()))?;
            self.eof = count == 0;
            self.size += count;
            if self.size > STREAM_LIMIT {
                return Err(Error::Invalid("Responses stream exceeded its size limit"));
            }
            self.decoder.push(&buffer[..count]).map_err(invalid)?;
        }
    }

    /// Output deltas and the completed reply become frames. Other events only
    /// update the stream's state.
    fn interpret(&mut self, event: &Value) -> Result<Option<Frame>, Error> {
        let kind = event["type"]
            .as_str()
            .ok_or(Error::Invalid("Responses event is missing its type"))?;
        self.track_identity(kind, event)?;
        let response = &event["response"];
        if let Some(usage) = response["usage"]
            .as_object()
            .or_else(|| event["usage"].as_object())
        {
            self.usage = Some(Value::Object(usage.clone()));
        }
        // Some streams include an incomplete status in the terminal response
        // itself. Check it before decoding any returned calls.
        let kind = match (kind, response["status"].as_str()) {
            ("response.completed", Some("incomplete")) => "response.incomplete",
            ("response.completed", Some("failed" | "cancelled")) => "response.failed",
            _ => kind,
        };
        Ok(match kind {
            "response.output_text.delta" | "response.refusal.delta" => {
                Some(output_delta(event, OutputChannel::Text)?)
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                Some(output_delta(event, OutputChannel::Reasoning)?)
            }
            "response.output_item.done" => {
                self.item_done(event)?;
                None
            }
            "response.completed" => Some(Frame::Completed(self.completed(response)?)),
            "response.failed" | "response.incomplete" | "error" => {
                let code = error_code(&response["incomplete_details"]["reason"])
                    .or_else(|| error_code(&response["error"]["code"]))
                    .or_else(|| error_code(&event["error"]["code"]))
                    .or_else(|| error_code(&event["code"]));
                let retry_after = syzygy_provider_projection::retry_after(
                    event["headers"]["retry-after"].as_str(),
                );
                if let Some(status) = event["status"].as_u64().filter(|s| (400..600).contains(s)) {
                    return Err(Error::Http {
                        status: status as u16,
                        code,
                        param: crate::error_param(&event["error"]["param"]),
                        retry_after,
                        usage: self.usage.clone().map(Box::new),
                    });
                }
                return Err(Error::Provider {
                    event: kind.to_owned(),
                    code,
                    retry_after,
                });
            }
            _ => None,
        })
    }

    /// Every event belongs to one response. Without a Content-Type header, the
    /// stream must identify itself before any output can escape the adapter.
    fn track_identity(&mut self, kind: &str, event: &Value) -> Result<(), Error> {
        let id = event["response"]["id"]
            .as_str()
            .or_else(|| event["response_id"].as_str());
        if self.require_created {
            if kind != "response.created" || id.is_none_or(str::is_empty) {
                return Err(Error::Invalid(
                    "Responses stream without a content type must start with response.created and a response ID",
                ));
            }
            self.require_created = false;
        }
        if let Some(id) = id {
            if self.response_id.as_deref().is_some_and(|known| known != id) {
                return Err(Error::Invalid("Responses stream mixed response IDs"));
            }
            self.response_id.get_or_insert_with(|| id.to_owned());
        }
        Ok(())
    }

    fn item_done(&mut self, event: &Value) -> Result<(), Error> {
        let index = event["output_index"].as_u64().ok_or(Error::Invalid(
            "completed Responses item is missing its index",
        ))?;
        if !event["item"].is_object() || self.items.insert(index, event["item"].clone()).is_some() {
            return Err(Error::Invalid(
                "invalid or duplicate completed Responses item",
            ));
        }
        Ok(())
    }

    /// Codex can send all items via output_item.done and finish with output: [].
    /// When the terminal event repeats output, it must agree with the stream.
    fn completed(&mut self, response: &Value) -> Result<ModelReply, Error> {
        let id = string(&response["id"])?;
        let output = match response.get("output") {
            Some(Value::Array(output)) if !output.is_empty() => {
                let agrees = |(index, item): (&u64, &Value)| {
                    let terminal = usize::try_from(*index)
                        .ok()
                        .and_then(|index| output.get(index));
                    terminal.is_some_and(|terminal| {
                        ITEM_FIELDS.iter().all(|field| {
                            item.get(field)
                                .is_none_or(|value| terminal.get(field) == Some(value))
                        })
                    })
                };
                if !self.items.iter().all(agrees) {
                    return Err(Error::Invalid(
                        "terminal Responses output differed from the streamed item",
                    ));
                }
                output.clone()
            }
            Some(Value::Array(_)) | None => {
                if self.items.keys().copied().ne(0..self.items.len() as u64) {
                    return Err(Error::Invalid("Responses stream skipped a completed item"));
                }
                std::mem::take(&mut self.items).into_values().collect()
            }
            Some(_) => return Err(Error::Invalid("invalid terminal Responses output")),
        };
        if id.is_empty() || output.iter().any(|item| !item["type"].is_string()) {
            return Err(Error::Invalid(
                "completed Responses stream has invalid output or identity",
            ));
        }
        let reply = crate::wire::reply(
            &self.binding,
            id.to_owned(),
            output,
            self.usage.clone(),
            &self.assignments,
        )?;
        if let Some(ws) = self.socket.take() {
            ws.complete(&self.binding, &reply)?;
        }
        Ok(reply)
    }
}

#[cfg(test)]
pub(crate) fn decode(source: &[u8], binding: &ProviderBinding) -> ResponseStream {
    ResponseStream::new(
        std::io::Cursor::new(source.to_vec()),
        binding.clone(),
        false,
    )
}

fn string(value: &Value) -> Result<&str, Error> {
    value
        .as_str()
        .ok_or(Error::Invalid("Responses event is missing a string field"))
}

fn output_delta(event: &Value, channel: OutputChannel) -> Result<Frame, Error> {
    Ok(Frame::Delta(OutputDelta {
        channel,
        text: string(&event["delta"])?.to_owned(),
    }))
}
