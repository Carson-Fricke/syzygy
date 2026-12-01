//! Project the settled timeline into a temporary Claude Code resume transcript.

use std::{
    fs::File,
    io::Write,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value, json};
use syzygy_runtime_contracts::model::{
    ModelItem, ModelReply, ProviderError, ReplayScope, ToolCall, ToolInput, ToolOutput,
    settled_calls,
};
use uuid::Uuid;

use crate::{ClaudeCode, PROVIDER, catalog::Catalog, local};

fn invalid(message: &str) -> ProviderError {
    ProviderError::invalid(message)
}

/// What reading and replaying native messages needs. Shared with running
/// responses so the tool catalogue outlives them.
pub(crate) struct Context {
    pub(crate) connection: String,
    pub(crate) model: String,
    pub(crate) catalog: Catalog,
}

pub(crate) struct Input {
    pub(crate) transcript: Option<PathBuf>,
    pub(crate) prompt: Option<Value>,
    pub(crate) system: String,
}

impl Context {
    fn scope(&self) -> ReplayScope<'_> {
        ReplayScope {
            provider: PROVIDER,
            model: &self.model,
            connection: &self.connection,
        }
    }

    pub(crate) fn reply(&self, message: Value) -> Result<ModelReply, ProviderError> {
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
                Some("tool_use") => calls.push(self.call(block)?),
                _ => return Err(invalid("unsupported Claude content block")),
            }
        }
        let native = Map::from_iter([("message".to_owned(), message)]);
        Ok(ModelReply {
            id,
            text,
            calls,
            replay: self.scope().seal(native),
        })
    }

    fn call(&self, block: &Value) -> Result<ToolCall, ProviderError> {
        let (namespace, name) = self
            .catalog
            .lookup(field(block, "name")?)
            .ok_or_else(|| invalid("Claude requested an unadvertised tool"))?;
        Ok(ToolCall {
            call_id: field(block, "id")?.to_owned(),
            namespace: Some(namespace.into()),
            name: name.into(),
            input: ToolInput::Function {
                arguments: block["input"].to_string(),
            },
        })
    }

    /// The retained native message, which must still project to the settled reply.
    fn native(&self, reply: &ModelReply) -> Result<Value, ProviderError> {
        if reply.replay.is_null() && reply.calls.is_empty() {
            return Ok(json!({"type":"message","role":"assistant","id":reply.id,
                "model":self.model,"content":[{"type":"text","text":reply.text}],
                "stop_reason":"end_turn"}));
        }
        let native = self
            .scope()
            .open(&reply.replay)?
            .get("message")
            .cloned()
            .ok_or_else(|| invalid("Claude replay has no native message"))?;
        let projected = self.reply(native.clone())?;
        if projected.id != reply.id
            || projected.calls != reply.calls
            || projected.text != reply.text
        {
            return Err(invalid("Claude replay differs from the settled response"));
        }
        Ok(native)
    }
}

impl ClaudeCode {
    pub(crate) fn input(&self, history: &[ModelItem], dir: &Path) -> Result<Input, ProviderError> {
        let mut messages = Vec::new();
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
                    messages.push(self.context.native(reply)?);
                    let blocks: Vec<_> = settled_calls(reply, results)?
                        .into_iter()
                        .map(|(call, result)| {
                            let content = match &result.output {
                                ToolOutput::Text(text) => json!([{"type":"text","text":text}]),
                                ToolOutput::Content(blocks) => json!(blocks),
                            };
                            json!({"type":"tool_result","tool_use_id":call.call_id,"content":content})
                        })
                        .collect();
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
            Some(write_transcript(messages, dir).map_err(local)?)
        };
        Ok(Input {
            transcript,
            prompt,
            system,
        })
    }
}

fn write_transcript(messages: Vec<Value>, dir: &Path) -> std::io::Result<PathBuf> {
    let session = Uuid::new_v4().to_string();
    let path = dir.join(format!("{session}.jsonl"));
    let mut file = File::create_new(&path)?;
    let mut parent = None;
    for message in messages {
        let uuid = Uuid::new_v4().to_string();
        let entry = json!({"type":message["role"],"message":message,"uuid":uuid,
            "parentUuid":parent,"sessionId":session,"isSidechain":false,"cwd":dir});
        writeln!(file, "{entry}")?;
        parent = Some(uuid);
    }
    Ok(path)
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str, ProviderError> {
    value[name]
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| ProviderError::invalid(format!("missing Claude {name}")))
}
