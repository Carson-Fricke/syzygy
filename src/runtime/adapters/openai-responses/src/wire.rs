//! Ordered Responses items, request encoding, and correlated tool replay.

use serde_json::{Map, Value, json};
use syzygy_provider_projection::{Media, media, text_document, token_usage};
use syzygy_runtime_contracts::model::{
    ErrorKind, Files, ModelItem, ModelReply, OutputFormat, Part, ReplayScope, RequestOptions,
    ToolCall, ToolInput, ToolOutput, settled_calls, valid_tool_name,
};

use crate::{Error, PROVIDER};

/// Settings of the ChatGPT Responses wire that stay the same for every
/// request a provider sends.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    pub parallel_tool_calls: bool,
    pub reasoning_summary: Option<String>,
    pub prompt_cache_key: Option<String>,
    /// Return reasoning in the encrypted form a later request can replay,
    /// since nothing is stored with the provider.
    pub encrypted_reasoning: bool,
    /// How much the model writes: `low`, `medium` or `high`.
    pub verbosity: Option<String>,
    /// Restate the effort before the first reply, as Codex does for models
    /// whose effort can change within a conversation.
    pub opening_effort: bool,
}

impl Settings {
    /// What Codex rust-v0.179.0 sends for `model`.
    pub fn codex(model: &str) -> Self {
        Self {
            parallel_tool_calls: true,
            encrypted_reasoning: true,
            verbosity: crate::catalog::verbosity(model),
            opening_effort: crate::catalog::updates_effort(model),
            ..Self::default()
        }
    }
}

use syzygy_runtime_contracts::model::ProviderBinding;

fn scope(binding: &ProviderBinding) -> ReplayScope<'_> {
    ReplayScope {
        provider: PROVIDER,
        model: &binding.model_id,
        connection: &binding.account,
    }
}

/// Build the exact wire body from settled history without credentials or requests.
pub(crate) fn prepare(
    model: &str,
    connection: &str,
    history: &[ModelItem],
    options: &RequestOptions,
    settings: &Settings,
) -> Result<(ProviderBinding, String), Error> {
    if model.trim().is_empty() || history.is_empty() {
        return Err(Error::Invalid(
            "a model and conversation input are required",
        ));
    }
    let binding = ProviderBinding {
        provider: PROVIDER.into(),
        account: connection.into(),
        model_id: model.into(),
    };
    let mut input = Vec::new();
    if let Some(instructions) = &options.instructions {
        input.push(text_message("developer", instructions));
    }
    let mut opening = options.reasoning_effort.as_deref();
    opening = opening.filter(|_| settings.opening_effort);
    for item in history {
        match item {
            ModelItem::Developer(text) => input.push(text_message("developer", text)),
            ModelItem::Reasoning(effort) => {
                // Of several changes in a row only the newest matters.
                input.pop_if(|last| last["type"] == "configuration_update");
                input.push(effort_update(effort));
                opening = None;
            }
            ModelItem::User(parts) => input.push(json!({
                "type": "message", "role": "user",
                "content": content(parts, options.files.as_ref())?,
            })),
            ModelItem::Assistant { reply, results } => {
                input.extend(opening.take().map(effort_update));
                if reply.replay.is_null() {
                    if !reply.text.is_empty() {
                        input.push(json!({"role":"assistant","content":reply.text}));
                    }
                    for call in &reply.calls {
                        let arguments = match &call.input {
                            ToolInput::Function { arguments } => arguments.clone(),
                            ToolInput::Custom { input } => json!({"input":input}).to_string(),
                        };
                        input.push(json!({"type":"function_call","call_id":call.call_id,"name":call.name,"arguments":arguments}));
                    }
                } else {
                    input.extend(native_output(&binding, reply)?.iter().cloned());
                }
                let pairs = settled_calls(reply, results)
                    .map_err(|_| Error::Invalid("incomplete tool results in replay"))?;
                for (call, result) in pairs {
                    let kind = match call.input {
                        ToolInput::Function { .. } => "function_call_output",
                        ToolInput::Custom { .. } if reply.replay.is_null() => {
                            "function_call_output"
                        }
                        ToolInput::Custom { .. } => "custom_tool_call_output",
                    };
                    let output = tool_output(&result.output, options.files.as_ref())?;
                    input.push(json!({"type":kind, "call_id":call.call_id, "output":output}));
                }
            }
        }
    }
    input.extend(opening.map(effort_update));
    let payload = serde_json::to_string(&encode(model, input, options, settings))
        .map_err(|_| Error::Invalid("could not encode Responses request"))?;
    Ok((binding, payload))
}

fn effort_update(effort: &str) -> Value {
    json!({"type":"configuration_update","reasoning":{"effort":effort}})
}

/// The retained output items of a reply produced for this model and account.
fn native_output<'a>(
    binding: &ProviderBinding,
    reply: &'a ModelReply,
) -> Result<&'a Vec<Value>, Error> {
    let native = scope(binding).open(&reply.replay).map_err(|error| {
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
    binding: &ProviderBinding,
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
        replay: scope(binding).seal(native),
    })
}

/// A tool's result as call output. Text alone is one string, as Codex sends
/// it; a result with an image, document or file is its parts in order as
/// input content. Call output has no failure flag, so a failed call says so
/// in its own text.
fn tool_output(output: &ToolOutput, files: Option<&Files>) -> Result<Value, Error> {
    let text = |part: &Part| matches!(part, Part::Text { .. } | Part::Json { .. });
    if output.parts.iter().all(text) {
        return Ok(output.to_text().into());
    }
    content(&output.parts, files).map(Value::Array)
}

/// Parts as input content: text and structured data as input text, an
/// image as an input image and a PDF as an input file, each inline, and a
/// text document as its text.
fn content(parts: &[Part], files: Option<&Files>) -> Result<Vec<Value>, Error> {
    let mut content = Vec::new();
    for part in parts {
        let media = media(part, files).map_err(|error| Error::Transport(error.to_string()))?;
        content.push(match (part, media) {
            (Part::Text { text }, _) => json!({"type":"input_text","text":text}),
            (Part::Json { value }, _) => json!({"type":"input_text","text":value.to_string()}),
            (_, Some(Media::Image { media_type, data })) => json!({"type":"input_image",
                "image_url":Media::data_url(&media_type, &data)}),
            (_, Some(Media::Pdf { data, name })) => json!({"type":"input_file",
                "filename":name.as_deref().unwrap_or("document.pdf"),
                "file_data":Media::data_url("application/pdf", &data)}),
            (_, Some(Media::Text { text, name })) => {
                json!({"type":"input_text","text":text_document(name.as_deref(), &text)})
            }
            (_, Some(Media::Note(text))) => json!({"type":"input_text","text":text}),
            (_, None) => continue,
        });
    }
    Ok(content)
}

fn text_message(role: &str, text: &str) -> Value {
    json!({
        "type": "message", "role": role,
        "content": [{"type": "input_text", "text": text}]
    })
}

fn encode(model: &str, input: Vec<Value>, options: &RequestOptions, settings: &Settings) -> Value {
    // Top-level tools go by their own names; others in their namespace.
    let mut tools = Vec::new();
    for namespace in &options.tools {
        if namespace.top_level() {
            tools.extend(namespace.tools.iter().map(|tool| json!(tool)));
        } else {
            tools.push(json!({
                "type": "namespace",
                "name": namespace.name,
                "description": namespace.description,
                "tools": namespace.tools,
            }));
        }
    }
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
    if options.fast {
        request["service_tier"] = json!(crate::catalog::FAST);
    }
    if settings.encrypted_reasoning {
        request["include"] = json!(["reasoning.encrypted_content"]);
    }
    if let Some(verbosity) = &settings.verbosity {
        request["text"]["verbosity"] = json!(verbosity);
    }
    if let Some(format) = &options.output_format {
        request["text"]["format"] = text_format(format);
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
