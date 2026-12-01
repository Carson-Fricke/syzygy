//! Consume one native Messages response from Claude Code's stream-json output.

use std::io::{self, BufRead, Read};

use serde_json::Value;
use syzygy_runtime_contracts::{OutputChannel, OutputDelta};

use crate::invalid;

const FRAME_LIMIT: u64 = 16 * 1024 * 1024;

pub(crate) fn message(
    mut stdout: impl BufRead,
    emit: &mut dyn FnMut(OutputDelta),
) -> io::Result<Value> {
    let mut native = Value::Null;
    let mut content = Vec::new();
    let mut open_block = None;
    let mut stop = None;
    let mut line = Vec::new();
    loop {
        line.clear();
        let size = std::io::Read::by_ref(&mut stdout)
            .take(FRAME_LIMIT + 1)
            .read_until(b'\n', &mut line)?;
        if size == 0 {
            return Err(invalid("Claude Code exited before completing the response"));
        }
        if size as u64 > FRAME_LIMIT {
            return Err(invalid("Claude Code output frame exceeded its size limit"));
        }
        let frame: Value = serde_json::from_slice(&line)?;
        if frame["parent_tool_use_id"].is_string() {
            continue;
        }
        match frame["type"].as_str() {
            Some("assistant") => {
                let part = &frame["message"];
                if let Some(error) = frame["error"].as_str() {
                    return Err(invalid(format!("Claude Code reported {error}")));
                }
                if open_block.is_none() || native.is_null() || part["id"] != native["id"] {
                    return Err(invalid(
                        "Claude Code returned an error or unexpected assistant message",
                    ));
                }
                let blocks = part["content"]
                    .as_array()
                    .ok_or_else(|| invalid("invalid Claude Code content"))?;
                content.extend(blocks.iter().cloned());
            }
            Some("stream_event") => {
                let event = &frame["event"];
                match event["type"].as_str() {
                    Some("message_start") if native.is_null() => {
                        native = event["message"].clone();
                        if native["role"] != "assistant"
                            || native["id"].as_str().is_none_or(str::is_empty)
                        {
                            return Err(invalid("missing Claude message identity"));
                        }
                    }
                    Some("content_block_start") if !native.is_null() && open_block.is_none() => {
                        open_block = Some(
                            event["index"]
                                .as_u64()
                                .ok_or_else(|| invalid("missing content index"))?,
                        );
                    }
                    Some("content_block_delta")
                        if open_block.is_some() && event["index"].as_u64() == open_block =>
                    {
                        let delta = &event["delta"];
                        let output = match delta["type"].as_str() {
                            Some("text_delta") => Some((OutputChannel::Text, &delta["text"])),
                            Some("thinking_delta") => {
                                Some((OutputChannel::Reasoning, &delta["thinking"]))
                            }
                            _ => None,
                        };
                        if let Some((channel, value)) = output {
                            let text = value
                                .as_str()
                                .ok_or_else(|| invalid("invalid Claude output delta"))?;
                            emit(OutputDelta {
                                channel,
                                text: text.to_owned(),
                            });
                        }
                    }
                    Some("content_block_stop")
                        if open_block.is_some() && event["index"].as_u64() == open_block =>
                    {
                        open_block = None;
                    }
                    Some("message_delta") if !native.is_null() && open_block.is_none() => {
                        if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                            stop = Some(reason.to_owned());
                            native["stop_sequence"] = event["delta"]["stop_sequence"].clone();
                        }
                        if let (Some(usage), Some(update)) =
                            (native["usage"].as_object_mut(), event["usage"].as_object())
                        {
                            usage.extend(update.clone());
                        }
                    }
                    Some("message_stop") if open_block.is_none() && !native.is_null() => {
                        let reason = stop
                            .as_deref()
                            .ok_or_else(|| invalid("interrupted Claude response"))?;
                        if !matches!(reason, "tool_use" | "end_turn" | "stop_sequence")
                            || content.is_empty()
                        {
                            return Err(invalid(format!("Claude response stopped with {reason}")));
                        }
                        if (reason == "tool_use") != content.iter().any(|b| b["type"] == "tool_use")
                        {
                            return Err(invalid("Claude stop reason differs from its tool calls"));
                        }
                        native["stop_reason"] = reason.into();
                        native["content"] = content.into();
                        return Ok(native);
                    }
                    Some("ping") => {}
                    _ => return Err(invalid("incomplete or out-of-order Claude stream")),
                }
            }
            Some("result") => {
                return Err(invalid(
                    "Claude Code finished without a complete model response",
                ));
            }
            _ => {}
        }
    }
}
