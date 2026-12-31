//! SSE decoders for Copilot's Chat Completions, Messages and Responses wires.

use std::collections::VecDeque;

use reqwest::header;
use serde_json::Value;
use syzygy_codec_chat_completions::{self as chat, Catalog as ChatCatalog};
use syzygy_codec_messages::Step as MessageStep;
use syzygy_codec_messages::{Assembler, Catalog as MessagesCatalog};
use syzygy_codec_responses::Decoder as ResponsesDecoder;
use syzygy_codec_responses::Step as ResponseStep;
use syzygy_provider_projection::{
    CompletionStream, SseDecoder, http_failure, http_failure_usage, is_event_stream,
};
use syzygy_runtime_contracts::model::{
    AssignmentTool, Frame, FrameStream, ProviderBinding, ProviderError, Response,
};

use crate::http::{self, LABEL};

const STREAM_LIMIT: usize = 64 * 1024 * 1024;

fn stream(response: Response, context: &str) -> Result<Response, ProviderError> {
    let status = response.status();
    if !status.is_success() {
        let headers = response.headers().clone();
        return Err(http::refuse(status.as_u16(), &headers, response, context));
    }
    let media = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    if !media.is_some_and(is_event_stream) {
        return Err(ProviderError::invalid(
            "GitHub Copilot response is not an SSE stream",
        ));
    }
    Ok(response)
}

pub(crate) fn chat_stream(
    response: Response,
    catalog: ChatCatalog,
) -> Result<FrameStream, ProviderError> {
    let response = stream(response, "GitHub Copilot refused the request")?;
    Ok(Box::new(ChatFrames {
        response,
        catalog,
        decoder: SseDecoder::default(),
        completion: CompletionStream::new(chat::finish_outcome),
        pending: VecDeque::new(),
        received: 0,
        eof: false,
        done: false,
    }))
}

struct ChatFrames {
    response: Response,
    catalog: ChatCatalog,
    decoder: SseDecoder,
    completion: CompletionStream,
    pending: VecDeque<Frame>,
    received: usize,
    eof: bool,
    done: bool,
}

impl Iterator for ChatFrames {
    type Item = Result<Frame, ProviderError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(frame) = self.pending.pop_front() {
                return Some(Ok(frame));
            }
            if self.done {
                return None;
            }
            if let Err(error) = self.advance() {
                self.done = true;
                let metadata = self.completion.take_metadata();
                return Some(Err(if metadata.is_empty() {
                    error
                } else {
                    self.catalog.failure(error, metadata.into())
                }));
            }
        }
    }
}

impl ChatFrames {
    fn advance(&mut self) -> Result<(), ProviderError> {
        let Some(event) = self.decoder.next_event(self.eof)? else {
            return self.read();
        };
        let pending = &mut self.pending;
        let completion = self
            .completion
            .push(&event, |delta| pending.push_back(Frame::Delta(delta)))?;
        if let Some(completion) = completion {
            let reply = self.catalog.reply(completion)?;
            self.pending.push_back(Frame::Completed(reply));
            self.done = true;
        }
        Ok(())
    }

    fn read(&mut self) -> Result<(), ProviderError> {
        if self.eof {
            return Err(ProviderError::transient(
                "GitHub Copilot stream ended before [DONE]",
            ));
        }
        self.eof =
            self.decoder
                .read_chunk(&mut self.response, &mut self.received, STREAM_LIMIT, LABEL)?;
        Ok(())
    }
}

pub(crate) fn messages_stream(
    response: Response,
    catalog: MessagesCatalog,
) -> Result<FrameStream, ProviderError> {
    let response = stream(response, "GitHub Copilot refused the request")?;
    Ok(Box::new(MessagesFrames {
        response,
        catalog,
        decoder: SseDecoder::default(),
        assembler: Assembler::default(),
        pending: VecDeque::new(),
        received: 0,
        eof: false,
        done: false,
    }))
}

struct MessagesFrames {
    response: Response,
    catalog: MessagesCatalog,
    decoder: SseDecoder,
    assembler: Assembler,
    pending: VecDeque<Frame>,
    received: usize,
    eof: bool,
    done: bool,
}

impl Iterator for MessagesFrames {
    type Item = Result<Frame, ProviderError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(frame) = self.pending.pop_front() {
                return Some(Ok(frame));
            }
            if self.done {
                return None;
            }
            if let Err(error) = self.advance() {
                self.done = true;
                return Some(Err(self.catalog.failure(error, self.assembler.partial())));
            }
        }
    }
}

impl MessagesFrames {
    fn advance(&mut self) -> Result<(), ProviderError> {
        let Some(data) = self.decoder.next_event(self.eof)? else {
            return self.read();
        };
        let event: Value = serde_json::from_str(&data).map_err(|_| {
            ProviderError::invalid("GitHub Copilot sent an unreadable stream event")
        })?;
        match self.assembler.push(&event)? {
            MessageStep::Failed => Err(message_error(&event["error"])),
            MessageStep::Nothing => Ok(()),
            MessageStep::Delta(delta) => {
                self.pending.push_back(Frame::Delta(delta));
                Ok(())
            }
            MessageStep::Message(message) => {
                let reply = self.catalog.reply(message)?;
                self.pending.push_back(Frame::Completed(reply));
                self.done = true;
                Ok(())
            }
        }
    }

    fn read(&mut self) -> Result<(), ProviderError> {
        if self.eof {
            return Err(ProviderError::transient(
                "GitHub Copilot stream ended before the message did",
            ));
        }
        self.eof =
            self.decoder
                .read_chunk(&mut self.response, &mut self.received, STREAM_LIMIT, LABEL)?;
        Ok(())
    }
}

fn message_error(value: &Value) -> ProviderError {
    let kind = value["type"].as_str().unwrap_or("error");
    let detail: String = value["message"]
        .as_str()
        .unwrap_or("no details")
        .chars()
        .take(500)
        .collect();
    let message = format!("GitHub Copilot refused the request ({kind}): {detail}");
    match kind {
        "rate_limit_error" | "overloaded_error" | "api_error" => ProviderError::transient(message),
        "authentication_error" | "permission_error" | "billing_error" => {
            ProviderError::auth(message)
        }
        _ => ProviderError::rejected(message),
    }
}

pub(crate) fn responses_stream(
    response: Response,
    binding: ProviderBinding,
    assignments: Vec<AssignmentTool>,
) -> Result<FrameStream, ProviderError> {
    let response = stream(response, "GitHub Copilot refused the request")?;
    Ok(Box::new(ResponsesFrames {
        response,
        decoder: SseDecoder::default(),
        events: ResponsesDecoder::new(binding, false),
        assignments,
        received: 0,
        eof: false,
        done: false,
    }))
}

struct ResponsesFrames {
    response: Response,
    decoder: SseDecoder,
    events: ResponsesDecoder,
    assignments: Vec<AssignmentTool>,
    received: usize,
    eof: bool,
    done: bool,
}

impl Iterator for ResponsesFrames {
    type Item = Result<Frame, ProviderError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.done {
                return None;
            }
            match self.advance() {
                Ok(Some(frame)) => return Some(Ok(frame)),
                Ok(None) => continue,
                Err(error) => {
                    self.done = true;
                    return Some(Err(error));
                }
            }
        }
    }
}

impl ResponsesFrames {
    fn advance(&mut self) -> Result<Option<Frame>, ProviderError> {
        let Some(data) = self.decoder.next_event(self.eof)? else {
            if self.eof {
                return Err(ProviderError::transient(
                    "GitHub Copilot stream ended before the response completed",
                ));
            }
            self.eof = self.decoder.read_chunk(
                &mut self.response,
                &mut self.received,
                STREAM_LIMIT,
                LABEL,
            )?;
            return Ok(None);
        };
        let event: Value = serde_json::from_str(&data).map_err(|_| {
            ProviderError::invalid("GitHub Copilot sent an unreadable stream event")
        })?;
        match self.events.push(&event, &self.assignments) {
            Ok(ResponseStep::Pending) => Ok(None),
            Ok(ResponseStep::Frame(frame)) => {
                if matches!(frame, Frame::Completed(_)) {
                    self.done = true;
                }
                Ok(Some(frame))
            }
            Ok(ResponseStep::Failed(kind)) => {
                Err(response_error(kind, &event, self.events.usage()))
            }
            Err(_) => Err(ProviderError::invalid(
                "GitHub Copilot sent an invalid stream event",
            )),
        }
    }
}

fn response_error(kind: &str, event: &Value, usage: Option<&Value>) -> ProviderError {
    let status = event["status"]
        .as_u64()
        .and_then(|status| u16::try_from(status).ok());
    let detail = event["response"]["error"]["message"]
        .as_str()
        .or_else(|| event["error"]["message"].as_str())
        .or_else(|| event["message"].as_str())
        .unwrap_or(match kind {
            "response.incomplete" => "the reply reached a limit",
            _ => "the response failed",
        });
    let mut error = if kind == "response.incomplete" {
        ProviderError::truncated(format!("GitHub Copilot stopped at a limit: {detail}"))
    } else if let Some(status) = status {
        http_failure(
            status,
            None,
            format!("GitHub Copilot refused the request: {detail}"),
        )
    } else {
        ProviderError::rejected(format!("GitHub Copilot failed the response: {detail}"))
    };
    if let Some(usage) = usage {
        error = http_failure_usage(error, usage);
    }
    error
}
