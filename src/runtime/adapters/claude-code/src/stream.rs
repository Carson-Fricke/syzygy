//! Read one native Messages response from Claude Code's stream-json output.

use std::{
    io::{BufRead, BufReader, Read},
    process::{Child, ChildStdout},
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::Duration,
};

use serde_json::{Value, json};
use syzygy_provider_projection::token_usage;
use syzygy_runtime_contracts::{
    OutputChannel, OutputDelta,
    model::{Frame, ProviderError},
};
use tempfile::TempDir;

use crate::{history::Context, local};

const FRAME_LIMIT: u64 = 16 * 1024 * 1024;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(600);

fn invalid(message: &str) -> ProviderError {
    ProviderError::invalid(message)
}

pub(crate) enum Step {
    Delta(OutputDelta),
    Message(Value),
}

/// Assembles the native assistant message from stream events and the CLI's
/// assistant frames, yielding readable deltas as they arrive.
#[derive(Default)]
pub(crate) struct Parser {
    native: Value,
    content: Vec<Value>,
    open_block: Option<u64>,
}

impl Parser {
    pub(crate) fn feed(&mut self, frame: &Value) -> Result<Option<Step>, ProviderError> {
        self.consume(frame).map_err(|error| self.failure(error))
    }

    /// The CLI can report cumulative counts with the final stop, with a
    /// result, or on an assistant frame, including when it fails.
    fn usage(&mut self, update: &Value) {
        if let Some(fields) = update.as_object() {
            if let Some(usage) = self.native["usage"].as_object_mut() {
                usage.extend(fields.clone());
            } else {
                self.native["usage"] = update.clone();
            }
        }
    }

    fn failure(&self, error: ProviderError) -> ProviderError {
        if self.native.is_null() {
            return error;
        }
        // A stop reason can arrive before the CLI closes the stream. Keep
        // it even if the last message_stop frame never arrives.
        let error = match self.native["stop_reason"].as_str() {
            Some(reason @ ("max_tokens" | "model_context_window_exceeded")) => {
                ProviderError::truncated(format!("Claude response stopped with {reason}"))
            }
            Some(reason @ ("refusal" | "content_filter")) => {
                ProviderError::filtered(format!("Claude response stopped with {reason}"))
            }
            _ => error,
        };
        error
            .with_usage(token_usage(&self.native["usage"]))
            .with_evidence(json!({"message":self.native}))
    }

    fn consume(&mut self, frame: &Value) -> Result<Option<Step>, ProviderError> {
        if frame["parent_tool_use_id"].is_string() {
            return Ok(None);
        }
        match frame["type"].as_str() {
            Some("assistant") => self.assistant(frame).map(|()| None),
            Some("stream_event") => self.event(&frame["event"]),
            Some("result") => {
                self.usage(&frame["usage"]);
                Err(ProviderError::rejected(format!(
                    "Claude Code finished without a complete model response: {}",
                    frame["result"].as_str().unwrap_or("no details")
                )))
            }
            _ => Ok(None),
        }
    }

    fn assistant(&mut self, frame: &Value) -> Result<(), ProviderError> {
        if let Some(error) = frame["error"].as_str() {
            self.usage(&frame["message"]["usage"]);
            return Err(ProviderError::rejected(format!(
                "Claude Code reported {error}"
            )));
        }
        let part = &frame["message"];
        if self.open_block.is_none() || self.native.is_null() || part["id"] != self.native["id"] {
            return Err(invalid(
                "Claude Code returned an unexpected assistant message",
            ));
        }
        self.usage(&part["usage"]);
        let blocks = part["content"]
            .as_array()
            .ok_or_else(|| invalid("invalid Claude Code content"))?;
        self.content.extend(blocks.iter().cloned());
        Ok(())
    }

    fn event(&mut self, event: &Value) -> Result<Option<Step>, ProviderError> {
        let started = !self.native.is_null();
        let in_open_block = self.open_block.is_some() && event["index"].as_u64() == self.open_block;
        match event["type"].as_str() {
            Some("message_start") if !started => {
                self.native = event["message"].clone();
                if self.native["role"] != "assistant"
                    || self.native["id"].as_str().is_none_or(str::is_empty)
                {
                    return Err(invalid("missing Claude message identity"));
                }
                // Only a later message_delta can establish a final reason.
                self.native["stop_reason"] = Value::Null;
            }
            Some("content_block_start") if started && self.open_block.is_none() => {
                let index = event["index"].as_u64();
                self.open_block = Some(index.ok_or_else(|| invalid("missing content index"))?);
            }
            Some("content_block_delta") if in_open_block => return delta(&event["delta"]),
            Some("content_block_stop") if in_open_block => self.open_block = None,
            Some("message_delta") if started && self.open_block.is_none() => {
                if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                    self.native["stop_reason"] = reason.into();
                    self.native["stop_sequence"] = event["delta"]["stop_sequence"].clone();
                }
                self.usage(&event["usage"]);
            }
            Some("message_stop") if started && self.open_block.is_none() => {
                self.usage(&event["usage"]);
                return self.finish().map(Some);
            }
            Some("ping") => {}
            _ => return Err(invalid("incomplete or out-of-order Claude stream")),
        }
        Ok(None)
    }

    fn finish(&mut self) -> Result<Step, ProviderError> {
        let reason = self.native["stop_reason"]
            .as_str()
            .ok_or_else(|| ProviderError::transient("interrupted Claude response"))?;
        if !matches!(reason, "tool_use" | "end_turn" | "stop_sequence") {
            return Err(ProviderError::rejected(format!(
                "Claude response stopped with {reason}"
            )));
        }
        if self.content.is_empty() {
            return Err(ProviderError::transient(
                "Claude returned no answer or tool calls",
            ));
        }
        let calls_tools = self.content.iter().any(|block| block["type"] == "tool_use");
        if (reason == "tool_use") != calls_tools {
            return Err(invalid("Claude stop reason differs from its tool calls"));
        }
        let mut native = std::mem::take(&mut self.native);
        native["content"] = std::mem::take(&mut self.content).into();
        Ok(Step::Message(native))
    }
}

fn delta(delta: &Value) -> Result<Option<Step>, ProviderError> {
    let (channel, value) = match delta["type"].as_str() {
        Some("text_delta") => (OutputChannel::Text, &delta["text"]),
        Some("thinking_delta") => (OutputChannel::Reasoning, &delta["thinking"]),
        _ => return Ok(None),
    };
    let text = value
        .as_str()
        .ok_or_else(|| invalid("invalid Claude output delta"))?;
    Ok(Some(Step::Delta(OutputDelta {
        channel,
        text: text.to_owned(),
    })))
}

/// Frames from one running CLI response. The process is stopped when the
/// response completes, fails, times out, or is dropped.
pub(crate) struct Response {
    lines: BufReader<ChildStdout>,
    parser: Parser,
    context: Arc<Context>,
    watchdog: Option<(mpsc::Sender<()>, JoinHandle<()>)>,
    done: bool,
    // Dropped last, after the watchdog has stopped the process.
    _workspace: TempDir,
}

impl Response {
    pub(crate) fn start(
        mut child: Child,
        workspace: TempDir,
        context: Arc<Context>,
    ) -> Result<Self, ProviderError> {
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            return Err(invalid("Claude Code output was not captured"));
        };
        let (stop, stopped) = mpsc::channel::<()>();
        let watchdog = thread::Builder::new()
            .name("claude-code-watchdog".into())
            .spawn(move || {
                let _ = stopped.recv_timeout(RESPONSE_TIMEOUT);
                let _ = child.kill();
                let _ = child.wait();
            })
            .map_err(local)?;
        Ok(Self {
            lines: BufReader::new(stdout),
            parser: Parser::default(),
            context,
            watchdog: Some((stop, watchdog)),
            done: false,
            _workspace: workspace,
        })
    }

    fn read_frame(&mut self) -> Result<Frame, ProviderError> {
        loop {
            let line = self
                .read_line()
                .map_err(|error| self.parser.failure(error))?;
            match self.parser.feed(&line)? {
                Some(Step::Delta(delta)) => return Ok(Frame::Delta(delta)),
                Some(Step::Message(message)) => {
                    return self.context.reply(message).map(Frame::Completed);
                }
                None => {}
            }
        }
    }

    fn read_line(&mut self) -> Result<Value, ProviderError> {
        let mut line = Vec::new();
        let size = (&mut self.lines)
            .take(FRAME_LIMIT + 1)
            .read_until(b'\n', &mut line)
            .map_err(|error| ProviderError::transient(format!("Claude Code output: {error}")))?;
        if size == 0 {
            return Err(ProviderError::transient(
                "Claude Code exited before completing the response",
            ));
        }
        if size as u64 > FRAME_LIMIT {
            return Err(invalid("Claude Code output frame exceeded its size limit"));
        }
        serde_json::from_slice(&line).map_err(|_| invalid("Claude Code emitted malformed JSON"))
    }

    fn stop(&mut self) {
        if let Some((stop, watchdog)) = self.watchdog.take() {
            drop(stop);
            let _ = watchdog.join();
        }
    }
}

impl Iterator for Response {
    type Item = Result<Frame, ProviderError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let frame = self.read_frame();
        if !matches!(frame, Ok(Frame::Delta(_))) {
            self.done = true;
            self.stop();
        }
        Some(frame)
    }
}

impl Drop for Response {
    fn drop(&mut self) {
        self.stop();
    }
}
