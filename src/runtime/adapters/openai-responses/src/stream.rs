//! Decode completed Responses items separately from visible output deltas.

use crate::wire::{Decoder, Step};
use std::io::Read;

use serde_json::{Map, Value};
use syzygy_provider_projection::{SseDecoder, token_usage};
use syzygy_runtime_contracts::model::{Frame, ProviderError};

use crate::{Error, error_code};
use syzygy_runtime_contracts::model::ProviderBinding;

pub(crate) const STREAM_LIMIT: usize = 32 * 1024 * 1024;
/// Frames read lazily from one HTTP response. Dropping it closes the response.
pub(crate) struct ResponseStream {
    source: Box<dyn Read + Send>,
    socket: Option<Box<crate::native::Exchange>>,
    decoder: SseDecoder,
    events: Decoder,
    size: usize,
    eof: bool,
    assignments: Vec<syzygy_runtime_contracts::model::AssignmentTool>,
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
            events: Decoder::new(binding, require_created),
            size: 0,
            eof: false,
            assignments: Vec::new(),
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
        if let Some(id) = self.events.response_id() {
            fields.insert("id".into(), id.into());
        }
        if let Error::Provider { event, code, .. } = &error {
            fields.insert("event".into(), event.as_str().into());
            if let Some(code) = code {
                fields.insert("code".into(), code.as_str().into());
            }
        }
        let mut error = ProviderError::from(error);
        if let Some(usage) = self.events.usage().cloned() {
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

    fn interpret(&mut self, event: &Value) -> Result<Option<Frame>, Error> {
        match self.events.push(event, &self.assignments)? {
            Step::Pending => Ok(None),
            Step::Frame(frame) => {
                if let Frame::Completed(reply) = &frame
                    && let Some(ws) = self.socket.take()
                {
                    ws.complete(self.events.binding(), reply)?;
                }
                Ok(Some(frame))
            }
            Step::Failed(kind) => {
                let response = &event["response"];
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
                        usage: self.events.usage().cloned().map(Box::new),
                    });
                }
                Err(Error::Provider {
                    event: kind.to_owned(),
                    code,
                    retry_after,
                })
            }
        }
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
