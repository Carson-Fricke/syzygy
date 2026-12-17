//! Ordered Responses items, request encoding, and correlated tool replay.

use serde_json::{Map, Value, json};
use syzygy_provider_projection::token_usage;
use syzygy_runtime_contracts::model::{
    ErrorKind, ModelItem, ModelReply, OutputFormat, ReplayScope, RequestOptions, ToolCall,
    ToolInput, ToolOutput, ToolPart, settled_calls, valid_tool_name,
};

use crate::{Error, PROVIDER};

/// Settings of the ChatGPT Responses wire that stay the same for every
/// request a provider sends.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    pub parallel_tool_calls: bool,
    pub reasoning_summary: Option<String>,
    pub prompt_cache_key: Option<String>,
}

/// Credential-free request bytes for one model, account and settled history.
#[derive(Clone)]
pub(crate) struct PreparedRequest {
    pub(crate) body: String,
    model: String,
    connection: String,
}

impl PreparedRequest {
    fn scope(&self) -> ReplayScope<'_> {
        ReplayScope {
            provider: PROVIDER,
            model: &self.model,
            connection: &self.connection,
        }
    }

    /// Build the exact wire body from settled history without credentials or requests.
    pub(crate) fn from_history(
        model: &str,
        connection: &str,
        history: &[ModelItem],
        options: &RequestOptions,
        settings: &Settings,
    ) -> Result<Self, Error> {
        if model.trim().is_empty() || history.is_empty() {
            return Err(Error::Invalid(
                "a model and conversation input are required",
            ));
        }
        let mut request = Self {
            body: String::new(),
            model: model.to_owned(),
            connection: connection.to_owned(),
        };
        let mut input = Vec::new();
        if let Some(instructions) = &options.instructions {
            input.push(text_message("developer", instructions));
        }
        for item in history {
            match item {
                ModelItem::Developer(text) => input.push(text_message("developer", text)),
                ModelItem::User(text) => input.push(text_message("user", text)),
                ModelItem::Assistant { reply, results } => {
                    if reply.replay.is_null() && reply.calls.is_empty() {
                        input.push(json!({"role":"assistant","content":reply.text}));
                        continue;
                    }
                    input.extend(request.native_output(reply)?.iter().cloned());
                    let pairs = settled_calls(reply, results)
                        .map_err(|_| Error::Invalid("incomplete tool results in replay"))?;
                    for (call, result) in pairs {
                        let kind = match call.input {
                            ToolInput::Function { .. } => "function_call_output",
                            ToolInput::Custom { .. } => "custom_tool_call_output",
                        };
                        let output = tool_output(&result.output);
                        input.push(json!({"type":kind, "call_id":call.call_id, "output":output}));
                    }
                }
            }
        }
        request.body = serde_json::to_string(&encode(model, input, options, settings))
            .map_err(|_| Error::Invalid("could not encode Responses request"))?;
        Ok(request)
    }

    /// The retained output items of a reply produced for this model and account.
    fn native_output<'a>(&self, reply: &'a ModelReply) -> Result<&'a Vec<Value>, Error> {
        let native = self.scope().open(&reply.replay).map_err(|error| {
            Error::Invalid(match error.kind {
                ErrorKind::Auth => "native Responses history belongs to another ChatGPT account",
                _ => "native Responses history belongs to another provider or model",
            })
        })?;
        let output = native
            .get("output")
            .and_then(Value::as_array)
            .ok_or(Error::Invalid("invalid native Responses replay"))?;
        if native.get("id").and_then(Value::as_str) != Some(reply.id.as_str())
            || decode_calls(output)? != reply.calls
        {
            return Err(Error::Invalid(
                "native Responses reply differs from retained history",
            ));
        }
        Ok(output)
    }

    pub(crate) fn reply(
        &self,
        id: String,
        output: Vec<Value>,
        usage: Option<Value>,
    ) -> Result<ModelReply, Error> {
        let calls = decode_calls(&output)?;
        let text = output_text(&output);
        let counts = usage.as_ref().and_then(token_usage);
        let native = Map::from_iter([
            ("id".into(), json!(id)),
            ("output".into(), Value::Array(output)),
            ("usage".into(), usage.unwrap_or(Value::Null)),
        ]);
        Ok(ModelReply {
            id,
            calls,
            text,
            usage: counts.map(Box::new),
            replay: self.scope().seal(native),
        })
    }
}

/// A tool's result as call output. Text alone is one string, as Codex sends
/// it; a result with an image is its parts in order as input text and input
/// images. Structured data is its compact JSON text. Call output has no
/// failure flag, so a failed call says so in its own text.
fn tool_output(output: &ToolOutput) -> Value {
    let image = |part: &ToolPart| matches!(part, ToolPart::Image { .. });
    if !output.parts.iter().any(image) {
        return output.to_text().into();
    }
    output
        .parts
        .iter()
        .map(|part| match part {
            ToolPart::Text { text } => json!({"type":"input_text","text":text}),
            ToolPart::Image { media_type, data } => json!({"type":"input_image",
                "image_url":format!("data:{media_type};base64,{data}")}),
            ToolPart::Json { value } => json!({"type":"input_text","text":value.to_string()}),
        })
        .collect()
}

fn text_message(role: &str, text: &str) -> Value {
    json!({
        "type": "message", "role": role,
        "content": [{"type": "input_text", "text": text}]
    })
}

fn encode(model: &str, input: Vec<Value>, options: &RequestOptions, settings: &Settings) -> Value {
    let tools: Vec<_> = options
        .tools
        .iter()
        .map(|namespace| {
            json!({
                "type": "namespace",
                "name": namespace.name,
                "description": namespace.description,
                "tools": namespace.tools,
            })
        })
        .collect();
    let mut request = json!({
        "model": model,
        "input": input,
        "tools": tools,
        "tool_choice": options.tool_choice,
        "parallel_tool_calls": settings.parallel_tool_calls,
        "stream": true,
        "store": false,
    });
    if let Some(effort) = &options.reasoning_effort {
        request["reasoning"]["effort"] = json!(effort);
    }
    if let Some(summary) = &settings.reasoning_summary {
        request["reasoning"]["summary"] = json!(summary);
    }
    if let Some(format) = &options.output_format {
        request["text"] = json!({"format": text_format(format)});
    }
    if let Some(key) = &settings.prompt_cache_key {
        request["prompt_cache_key"] = json!(key);
    }
    request
}

/// The Responses `text.format` control for an output format.
fn text_format(format: &OutputFormat) -> Value {
    match format {
        OutputFormat::Text => json!({"type":"text"}),
        OutputFormat::JsonObject => json!({"type":"json_object"}),
        OutputFormat::JsonSchema {
            name,
            description,
            schema,
            strict,
        } => {
            let mut format = json!({"type":"json_schema","name":name,"schema":schema});
            if let Some(description) = description {
                format["description"] = json!(description);
            }
            if let Some(strict) = strict {
                format["strict"] = json!(strict);
            }
            format
        }
    }
}

fn output_text(output: &[Value]) -> String {
    output
        .iter()
        .filter(|item| item["type"] == "message")
        .filter_map(|item| item["content"].as_array())
        .flatten()
        .filter_map(|content| match content["type"].as_str() {
            Some("output_text") => content["text"].as_str(),
            Some("refusal") => content["refusal"].as_str(),
            _ => None,
        })
        .collect()
}

fn decode_calls(output: &[Value]) -> Result<Vec<ToolCall>, Error> {
    let mut calls = Vec::new();
    for item in output {
        let input = match item["type"].as_str() {
            Some("function_call") => ToolInput::Function {
                arguments: field(item, "arguments")?.to_owned(),
            },
            Some("custom_tool_call") => ToolInput::Custom {
                input: field(item, "input")?.to_owned(),
            },
            _ => continue,
        };
        let call_id = field(item, "call_id")?;
        let name = field(item, "name")?;
        if call_id.is_empty() || !valid_tool_name(name) {
            return Err(Error::Invalid("invalid Responses tool call"));
        }
        let namespace = item
            .get("namespace")
            .filter(|value| !value.is_null())
            .map(|value| {
                value
                    .as_str()
                    .filter(|name| valid_tool_name(name))
                    .ok_or(Error::Invalid("invalid Responses tool namespace"))
            })
            .transpose()?
            .map(str::to_owned);
        calls.push(ToolCall {
            call_id: call_id.to_owned(),
            namespace,
            name: name.to_owned(),
            input,
        });
    }
    Ok(calls)
}

fn field<'a>(item: &'a Value, name: &str) -> Result<&'a str, Error> {
    item[name].as_str().ok_or(Error::Invalid(
        "Responses tool call is missing a string field",
    ))
}
