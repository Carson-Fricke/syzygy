//! Ordered Responses items, request encoding, and correlated tool replay.

mod stream;
pub use stream::{Decoder, Step};

use syzygy_runtime_contracts::model::ProviderOutcome;

/// Recognized terminal reasons for hosts receiving already-decoded completions.
pub fn finish_outcome(reason: &str) -> Option<ProviderOutcome> {
    match reason {
        "completed" => Some(ProviderOutcome::Completed),
        "max_output_tokens" | "length" => Some(ProviderOutcome::Truncated),
        "content_filter" | "content_policy_violation" => Some(ProviderOutcome::Filtered),
        _ => None,
    }
}

use serde_json::{Map, Value, json};
use syzygy_provider_projection::{Media, media, text_document, token_usage};
use syzygy_runtime_contracts::model::{
    ErrorKind, Files, ModelItem, ModelReply, OutputFormat, Part, ProviderTool, ReplayScope,
    RequestOptions, Tool, ToolCall, ToolInput, ToolOutput, settled_calls, valid_tool_name,
};

use syzygy_runtime_contracts::model::{ProviderError, WireContract};

/// The service tier used by the Responses API for fast requests.
pub const FAST: &str = "priority";

#[derive(Debug)]
pub enum Error {
    Invalid(&'static str),
    Media(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(text) => f.write_str(text),
            Self::Media(text) => f.write_str(text),
        }
    }
}
impl std::error::Error for Error {}

impl From<Error> for ProviderError {
    fn from(error: Error) -> Self {
        match error {
            Error::Invalid(text) => Self::invalid(text),
            Error::Media(text) => Self::disconnected(text),
        }
    }
}

/// Request settings supplied by the caller, with no account credentials.
#[derive(Clone, Copy, Debug)]
pub struct Format<'a> {
    pub replay_provider: &'a str,
    pub protocol: Protocol,
    pub parallel_tool_calls: bool,
    pub reasoning_summary: Option<&'a str>,
    pub prompt_cache_key: Option<&'a str>,
    pub encrypted_reasoning: bool,
    pub verbosity: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Protocol {
    #[default]
    Standard,
    AppServer,
}

impl Protocol {
    pub const fn contract(self) -> WireContract {
        WireContract::new(
            match self {
                Self::AppServer => "Codex App Server",
                Self::Standard => "OpenAI Responses",
            },
            1,
        )
    }
}

use syzygy_runtime_contracts::model::ProviderBinding;

fn scope(binding: &ProviderBinding) -> ReplayScope<'_> {
    ReplayScope {
        provider: &binding.provider,
        model: &binding.model_id,
        connection: &binding.account,
    }
}

/// Encode declarations explicitly. Changes to the audit representation cannot change the wire.
fn declaration(tool: &Tool) -> Value {
    match tool {
        Tool::Function(f) => {
            json!({"type":"function","name":f.name,"description":f.description,"parameters":f.parameters,"strict":f.strict})
        }
        Tool::Custom {
            name,
            description,
            format,
        } => {
            let mut d = json!({"type":"custom","name":name,"description":description});
            if let Some(format) = format {
                d["format"] = format.clone();
            }
            d
        }
    }
}

/// Build the exact wire body from settled history without credentials or requests.
pub fn prepare<'a>(
    model: &str,
    connection: &str,
    history: &[ModelItem],
    options: &RequestOptions,
    settings: impl Into<Format<'a>>,
) -> Result<(ProviderBinding, String), Error> {
    let (binding, body) = render(model, connection, history, options, settings)?;
    Ok((binding, body.to_string()))
}

pub fn render<'a>(
    model: &str,
    connection: &str,
    history: &[ModelItem],
    options: &RequestOptions,
    settings: impl Into<Format<'a>>,
) -> Result<(ProviderBinding, Value), Error> {
    if model.trim().is_empty() || history.is_empty() {
        return Err(Error::Invalid(
            "a model and conversation input are required",
        ));
    }
    let settings = settings.into();
    let binding = ProviderBinding {
        provider: settings.replay_provider.into(),
        account: connection.into(),
        model_id: model.into(),
    };
    let mut input = Vec::with_capacity(history.len() + 1);
    if let Some(instructions) = &options.instructions {
        input.push(text_message("developer", instructions));
    }
    // Preserve request-scoped reasoning for older histories that recorded
    // changes in the conversation. Use the most recent selection.
    let mut effort = options.reasoning_effort.as_deref();
    for item in history {
        match item {
            ModelItem::Developer(text) => input.push(text_message("developer", text)),
            ModelItem::Reasoning(next) => effort = Some(next),
            ModelItem::Agent {
                author,
                recipient,
                parts,
            } if settings.protocol == Protocol::AppServer
                || parts.iter().any(|p| matches!(p, Part::TaskPayload { .. })) =>
            {
                let blocks = if let [header, Part::TaskPayload { text }] = parts.as_slice() {
                    let mut blocks = content(std::slice::from_ref(header), options.files.as_ref())?;
                    blocks.push(json!({"type":"encrypted_content","encrypted_content":text}));
                    blocks
                } else {
                    content(parts, options.files.as_ref())?
                };
                input.push(json!({"type":"agent_message","author":author,"recipient":recipient,"content":blocks}));
            }
            ModelItem::User(parts) | ModelItem::Agent { parts, .. } => input.push(json!({
                "type": "message", "role": "user",
                "content": content(parts, options.files.as_ref())?,
            })),
            ModelItem::Assistant { reply, results } => {
                let pairs = settled_calls(reply, results)
                    .map_err(|_| Error::Invalid("incomplete tool results in replay"))?;
                if reply.replay.is_null() {
                    if !reply.text.is_empty() {
                        input.push(json!({"role":"assistant","content":reply.text}));
                    }
                    for (call, _) in &pairs {
                        let mut item = match &call.input {
                            ToolInput::Function { arguments } => {
                                json!({"type":"function_call","call_id":call.call_id,"name":call.name,"arguments":arguments})
                            }
                            ToolInput::Custom { input } => json!({
                                "type":"custom_tool_call", "call_id":call.call_id,
                                "name":call.name, "input":input, "status":"completed"
                            }),
                        };
                        if let Some(group) = &call.namespace {
                            item["namespace"] = json!(group);
                        }
                        input.push(item);
                    }
                } else {
                    input.extend(native_output(&binding, reply)?.iter().cloned());
                }
                for (call, result) in pairs {
                    let kind = match call.input {
                        ToolInput::Function { .. } => "function_call_output",
                        ToolInput::Custom { .. } => "custom_tool_call_output",
                    };
                    let output = tool_output(&result.output, options.files.as_ref())?;
                    input.push(json!({"type":kind, "call_id":call.call_id, "output":output}));
                }
            }
        }
    }
    Ok((binding, encode(model, input, options, settings, effort)?))
}

/// The retained output items of a reply produced for this model and account.
pub fn native_output<'a>(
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
    if native.get("id").and_then(Value::as_str) != Some(reply.id.as_str()) || {
        // Replay uses the saved declaration, including unannotated legacy calls.
        let decoded = decode_calls(output, |index, _, _| {
            reply
                .calls
                .get(index)
                .is_some_and(|c| c.assignment.is_some())
        })?;
        decoded != reply.calls
    } {
        return Err(Error::Invalid(
            "native Responses reply differs from retained history",
        ));
    }
    Ok(output)
}

pub fn reply(
    binding: &ProviderBinding,
    id: String,
    output: Vec<Value>,
    usage: Option<Value>,
    assignments: &[syzygy_runtime_contracts::model::AssignmentTool],
) -> Result<ModelReply, Error> {
    let calls = decode_calls(&output, |_, ns, name| {
        assignments.iter().any(|tool| tool.matches(ns, name))
    })?;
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

/// A script result keeps one part per emitted item. Other text-only results
/// are one string. Mixed content retains its input order.
fn tool_output(output: &ToolOutput, files: Option<&Files>) -> Result<Value, Error> {
    let text = |part: &Part| {
        matches!(
            part,
            Part::Text { .. }
                | Part::TaskPayload { .. }
                | Part::Json { .. }
                | Part::ToolReference { .. }
        )
    };
    if !output.preserve_parts && output.parts.iter().all(text) {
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
        let media = media(part, files).map_err(|error| Error::Media(error.to_string()))?;
        content.push(match (part, media) {
            (Part::TaskPayload { .. }, _) => {
                return Err(Error::Invalid("opaque assignment outside an agent message"));
            }
            (Part::Text { text }, _) => {
                json!({"type":"input_text","text":text})
            }
            (Part::Json { .. } | Part::ToolReference { .. }, _) => {
                json!({"type":"input_text","text":part.to_text()})
            }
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

fn encode(
    model: &str,
    input: Vec<Value>,
    options: &RequestOptions,
    settings: Format<'_>,
    effort: Option<&str>,
) -> Result<Value, Error> {
    // Top-level tools go by their own names; others in their namespace.
    let mut tools = Vec::new();
    for namespace in &options.tools {
        if namespace.top_level() {
            tools.extend(namespace.tools.iter().map(declaration));
        } else {
            tools.push(json!({
                "type": "namespace",
                "name": namespace.name,
                "description": namespace.description,
                "tools": namespace.tools.iter().map(declaration).collect::<Vec<_>>(),
            }));
        }
    }
    for tool in &options.provider_tools {
        if let ProviderTool::WebSearch {
            allowed_domains,
            blocked_domains,
        } = tool
        {
            if tools.iter().any(|declaration| {
                declaration["name"] == "web_search" || declaration["type"] == "web_search"
            }) {
                return Err(Error::Invalid("duplicate Responses tool web_search"));
            }
            let mut search = if settings.protocol == Protocol::AppServer {
                json!({"type":"web_search","external_web_access":true,"search_content_types":["text","image"]})
            } else {
                json!({"type":"web_search"})
            };
            if !allowed_domains.is_empty() {
                search["filters"]["allowed_domains"] = json!(allowed_domains);
            }
            if !blocked_domains.is_empty() {
                search["filters"]["blocked_domains"] = json!(blocked_domains);
            }
            tools.push(search);
        }
    }
    let code_mode = options.presentation.script_execution;
    let mut request = json!({
        "model": model,
        "input": null,
        "tools": null,
        "tool_choice": options.tool_choice,
        "parallel_tool_calls": settings.parallel_tool_calls && !code_mode,
        "stream": true,
        "store": false,
    });
    // Move already-rendered arrays into the ordered request. json! on those
    // arrays would visit every item and copy each nested string again.
    request["input"] = Value::Array(input);
    request["tools"] = Value::Array(tools);
    if code_mode && settings.protocol == Protocol::AppServer {
        let tools = request.as_object_mut().unwrap().remove("tools").unwrap();
        request["input"].as_array_mut().unwrap().insert(
            0,
            json!({"type":"additional_tools","role":"developer","tools":tools}),
        );
        request["reasoning"]["context"] = json!("all_turns");
    }
    if let Some(effort) = effort {
        request["reasoning"]["effort"] = json!(effort);
    }
    if let Some(summary) = &settings.reasoning_summary {
        request["reasoning"]["summary"] = json!(summary);
    }
    if options.fast {
        request["service_tier"] = json!(FAST);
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
    Ok(request)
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

fn decode_calls(
    output: &[Value],
    declared: impl Fn(usize, Option<&str>, &str) -> bool,
) -> Result<Vec<ToolCall>, Error> {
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
        let assignment = if declared(calls.len(), namespace.as_deref(), name) {
            use syzygy_runtime_contracts::model::Assignment;
            // Only an explicitly empty list marks plaintext on a direct function call.
            Some(
                if item["encrypted_function_args"]
                    .as_array()
                    .is_some_and(Vec::is_empty)
                {
                    Assignment::Plaintext
                } else {
                    Assignment::Encrypted
                },
            )
        } else {
            None
        };
        calls.push(ToolCall {
            assignment,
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
