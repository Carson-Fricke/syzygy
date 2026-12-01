//! Project the settled timeline into a temporary Claude Code resume transcript.

use std::{
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde_json::{Value, json};
use syzygy_runtime_contracts::model::{
    ModelItem, ModelReply, ToolCall, ToolInput, ToolOutput, validate_calls,
};
use uuid::Uuid;

use crate::{ClaudeCode, invalid};

pub(crate) struct Input {
    pub(crate) transcript: Option<PathBuf>,
    pub(crate) prompt: Option<Value>,
    pub(crate) system: String,
}

impl ClaudeCode {
    pub(crate) fn reply(&self, message: Value) -> io::Result<ModelReply> {
        if message["role"] != "assistant" {
            return Err(invalid("expected a native Claude assistant message"));
        }
        let id = field(&message, "id")?.to_owned();
        let mut text = String::new();
        let mut calls = Vec::new();
        for block in message["content"]
            .as_array()
            .ok_or_else(|| invalid("invalid Claude content"))?
        {
            match block["type"].as_str() {
                Some("text") => text.push_str(
                    block["text"]
                        .as_str()
                        .ok_or_else(|| invalid("invalid Claude text"))?,
                ),
                Some("thinking" | "redacted_thinking") => {}
                Some("tool_use") => {
                    let (namespace, name) = self
                        .catalog
                        .lookup(field(block, "name")?)
                        .ok_or_else(|| invalid("Claude requested an unadvertised tool"))?;
                    if !block["input"].is_object() {
                        return Err(invalid("Claude tool input must be an object"));
                    }
                    calls.push(ToolCall {
                        call_id: field(block, "id")?.to_owned(),
                        namespace: Some(namespace.into()),
                        name: name.into(),
                        input: ToolInput::Function {
                            arguments: serde_json::to_string(&block["input"])?,
                        },
                    });
                }
                _ => return Err(invalid("unsupported Claude content block")),
            }
        }
        validate_calls(&calls, []).map_err(invalid)?;
        Ok(ModelReply {
            id,
            text,
            calls,
            replay: json!({"provider":"claude-code","connection":self.scope,"model":self.model,"message":message}),
        })
    }

    pub(crate) fn input(&self, history: &[ModelItem], dir: &Path) -> io::Result<Input> {
        let mut messages = Vec::new();
        let mut previous = Vec::new();
        let mut system = self.instructions.clone();
        for item in history {
            match item {
                ModelItem::Developer(text) => {
                    if !system.is_empty() {
                        system.push_str("\n\n");
                    }
                    system.push_str(text);
                }
                ModelItem::User(text) => messages.push(json!({"role":"user","content":text})),
                ModelItem::Assistant { reply, results } => {
                    let native = if reply.replay.is_null() && reply.calls.is_empty() {
                        json!({"type":"message","role":"assistant","id":reply.id,"model":self.model,
                            "content":[{"type":"text","text":reply.text}],"stop_reason":"end_turn"})
                    } else {
                        let evidence = &reply.replay;
                        if evidence["provider"] != "claude-code"
                            || evidence["connection"] != self.scope
                            || evidence["model"] != self.model
                        {
                            return Err(invalid(
                                "Claude replay belongs to a different provider, account or model",
                            ));
                        }
                        let native = evidence["message"].clone();
                        let projected = self.reply(native.clone())?;
                        if projected.id != reply.id
                            || projected.calls != reply.calls
                            || projected.text != reply.text
                        {
                            return Err(invalid("Claude replay differs from the settled response"));
                        }
                        native
                    };
                    validate_calls(&reply.calls, previous.iter().copied()).map_err(invalid)?;
                    previous.extend(reply.calls.iter().map(|call| call.call_id.as_str()));
                    messages.push(native);
                    if reply.calls.len() != results.len() {
                        return Err(invalid("incomplete Claude tool result group"));
                    }
                    let mut blocks = Vec::new();
                    for (call, result) in reply.calls.iter().zip(results) {
                        if result.call_id != call.call_id {
                            return Err(invalid("Claude result differs from its tool call"));
                        }
                        let content = match &result.output {
                            ToolOutput::Text(text) => json!([{"type":"text","text":text}]),
                            ToolOutput::Content(blocks) => json!(blocks),
                        };
                        blocks.push(json!({"type":"tool_result","tool_use_id":call.call_id,"content":content}));
                    }
                    if !blocks.is_empty() {
                        messages.push(json!({"role":"user","content":blocks}));
                    }
                }
            }
        }
        let last = messages
            .last()
            .filter(|message| message["role"] == "user")
            .ok_or_else(|| invalid("Claude needs a user message or settled tool results"))?;
        // Claude repairs a dangling tool_use on load. The entire settled result
        // group must already be in the transcript when it resumes the turn.
        let prompt = if last["content"].is_array() {
            None
        } else {
            messages.pop()
        };
        let transcript = if messages.is_empty() {
            None
        } else {
            let session = Uuid::new_v4().to_string();
            let path = dir.join(format!("{session}.jsonl"));
            let mut file = File::create_new(&path)?;
            let mut parent = None;
            for message in messages {
                let uuid = Uuid::new_v4().to_string();
                let entry = json!({"type":message["role"],"message":message,"uuid":uuid,"parentUuid":parent,
                    "sessionId":session,"isSidechain":false,"cwd":dir});
                serde_json::to_writer(&mut file, &entry)?;
                file.write_all(b"\n")?;
                parent = Some(uuid);
            }
            Some(path)
        };
        Ok(Input {
            transcript,
            prompt,
            system,
        })
    }
}

fn field<'a>(value: &'a Value, name: &str) -> io::Result<&'a str> {
    value[name]
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| invalid(format!("missing Claude {name}")))
}
