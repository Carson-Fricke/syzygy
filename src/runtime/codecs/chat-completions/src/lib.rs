//! The chat completions wire: tool names, the exact request body, replay of
//! settled replies, and reading a completed response.

use syzygy_runtime_contracts::model::ProviderOutcome;

/// Recognized terminal reasons for hosts receiving already-decoded completions.
pub fn finish_outcome(reason: &str) -> Option<ProviderOutcome> {
    match reason {
        "stop" | "tool_calls" => Some(ProviderOutcome::Completed),
        "length" => Some(ProviderOutcome::Truncated),
        "content_filter" => Some(ProviderOutcome::Filtered),
        "error" => Some(ProviderOutcome::Failed),
        _ => None,
    }
}

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use syzygy_provider_projection::{
    Media, REASONING_DETAILS, SCALAR_REASONING_FIELDS, StreamCompletion, media, text_document,
    token_usage,
};
use syzygy_runtime_contracts::model::{
    Files, ModelItem, ModelReply, OutputFormat, Part, ProviderError, ReplayScope, RequestOptions,
    Tool, ToolCall, ToolChoice, ToolInput, ToolResult, settled_calls,
};

mod family;
use family::Family;
use syzygy_provider_projection::ToolNames;
use syzygy_runtime_contracts::model::{Dialect, WireContract};

pub const fn contract(dialect: Dialect) -> WireContract {
    WireContract::new(
        match dialect {
            Dialect::OpenRouter => "OpenRouter Chat Completions",
            Dialect::DeepSeek => "DeepSeek Chat Completions",
            Dialect::Plain => "Chat Completions",
        },
        1,
    )
}

/// Only the request format and replay identity travel into the codec.
pub struct Format<'a> {
    pub dialect: Dialect,
    pub tool_names: ToolNames,
    pub upstream: Option<&'a str>,
    pub replay_provider: &'a str,
}

/// What reading a completion needs: the model and connection that scope its
/// replay evidence, and the request's tools by wire name.
pub struct Catalog {
    replay_provider: String,
    dialect: Dialect,
    model: String,
    connection: String,
    naming: ToolNames,
    family: Family,
    names: HashMap<String, (String, String)>,
}

/// The exact request body for a response to `history`, and the catalogue that
/// reads the response. Options were checked against the provider's
/// capabilities, so every tool is a function tool.
pub fn prepare(
    model: &str,
    connection: &str,
    settings: Format<'_>,
    history: &[ModelItem],
    options: &RequestOptions,
) -> Result<(Catalog, String), ProviderError> {
    if model.trim().is_empty() {
        return Err(ProviderError::invalid("OpenRouter needs a model"));
    }
    if history.is_empty() {
        return Err(ProviderError::invalid("empty conversation"));
    }
    let mut catalog = Catalog {
        replay_provider: settings.replay_provider.into(),
        model: model.into(),
        connection: connection.into(),
        naming: settings.tool_names,
        dialect: settings.dialect,
        family: if settings.dialect == Dialect::DeepSeek {
            Family::DeepSeek
        } else {
            Family::of(model)
        },
        names: HashMap::new(),
    };
    let tools = catalog.advertise(options)?;
    let mut messages = Vec::new();
    if let Some(instructions) = options
        .instructions
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        messages.push(json!({"role":"system","content":instructions}));
    }
    for item in history {
        match item {
            ModelItem::Developer(text) => messages.push(json!({"role":"system","content":text})),
            ModelItem::Reasoning(_) => {
                return Err(ProviderError::invalid(
                    "chat completions keep one reasoning effort per request",
                ));
            }
            ModelItem::User(parts) | ModelItem::Agent { parts, .. } => messages
                .push(json!({"role":"user",
                "content":content(parts, options.files.as_ref())?})),
            ModelItem::Assistant { reply, results } => {
                catalog.assistant(reply, results, options.files.as_ref(), &mut messages)?
            }
        }
    }
    let mut body = json!({"model":model,"messages":messages,"stream":true});
    if let Some(limit) = options.max_output_tokens {
        body["max_tokens"] = limit.into();
    }
    if options.tool_choice != ToolChoice::Auto {
        body["tool_choice"] = json!(options.tool_choice);
    }
    if !tools.is_empty() {
        body["tools"] = tools.into();
    }
    if let Some(format) = &options.output_format {
        body["response_format"] = response_format(format);
    }
    if settings.dialect != Dialect::OpenRouter {
        if settings.upstream.is_some() {
            return Err(ProviderError::invalid(
                "only OpenRouter selects an upstream",
            ));
        }
        if let Some(effort) = &options.reasoning_effort {
            let deepseek = settings.dialect == Dialect::DeepSeek;
            if deepseek && !matches!(effort.as_str(), "high" | "max") {
                return Err(ProviderError::invalid(
                    "unsupported DeepSeek reasoning effort",
                ));
            }
            body["reasoning_effort"] = json!(effort);
        }
        return Ok((catalog, body.to_string()));
    }
    body.as_object_mut().unwrap().extend(routing_parameters(
        options.reasoning_effort.as_deref(),
        settings.upstream,
    ));
    Ok((catalog, body.to_string()))
}

/// Parts as user content. Text alone is one string; otherwise each part in
/// order: text and structured data as text, an image as an image URL and a
/// PDF as a file, each inline, and a text document as its text.
fn content(parts: &[Part], files: Option<&Files>) -> Result<Value, ProviderError> {
    let text = |part: &Part| {
        matches!(
            part,
            Part::Text { .. }
                | Part::TaskPayload { .. }
                | Part::Json { .. }
                | Part::ToolReference { .. }
        )
    };
    if parts.iter().all(text) {
        let texts: Vec<String> = parts.iter().map(Part::to_text).collect();
        return Ok(texts.join("\n").into());
    }
    let mut content = Vec::new();
    for part in parts {
        content.push(match (part, media(part, files)?) {
            (Part::TaskPayload { .. }, _) => {
                return Err(ProviderError::invalid("unsupported encrypted assignment"));
            }
            (Part::Text { text }, _) => {
                json!({"type":"text","text":text})
            }
            (Part::Json { .. } | Part::ToolReference { .. }, _) => {
                json!({"type":"text","text":part.to_text()})
            }
            (_, Some(Media::Image { media_type, data })) => json!({"type":"image_url",
                "image_url":{"url":Media::data_url(&media_type, &data)}}),
            (_, Some(Media::Pdf { data, name })) => json!({"type":"file","file":{
                "filename":name.as_deref().unwrap_or("document.pdf"),
                "file_data":Media::data_url("application/pdf", &data)}}),
            (_, Some(Media::Text { text, name })) => {
                json!({"type":"text","text":text_document(name.as_deref(), &text)})
            }
            (_, Some(Media::Note(text))) => json!({"type":"text","text":text}),
            (_, None) => continue,
        });
    }
    Ok(content.into())
}

fn response_format(format: &OutputFormat) -> Value {
    match format {
        OutputFormat::Text => json!({"type":"text"}),
        OutputFormat::JsonObject => json!({"type":"json_object"}),
        OutputFormat::JsonSchema {
            name,
            description,
            schema,
            strict,
        } => {
            let mut definition = json!({"name":name});
            if let Some(description) = description {
                definition["description"] = description.as_str().into();
            }
            definition["schema"] = schema.clone();
            if let Some(strict) = strict {
                definition["strict"] = (*strict).into();
            }
            json!({"type":"json_schema","json_schema":definition})
        }
    }
}

impl Catalog {
    fn scope(&self) -> ReplayScope<'_> {
        ReplayScope {
            provider: &self.replay_provider,
            model: &self.model,
            connection: &self.connection,
        }
    }

    /// Name each function tool for the wire and describe it.
    fn advertise(&mut self, options: &RequestOptions) -> Result<Vec<Value>, ProviderError> {
        let mut tools = Vec::new();
        for namespace in &options.tools {
            for tool in &namespace.tools {
                let Tool::Function(function) = tool else {
                    continue;
                };
                let wire = self.naming.wire(&namespace.name, &function.name);
                let owner = (namespace.name.clone(), function.name.clone());
                if self.names.insert(wire.clone(), owner).is_some() {
                    return Err(ProviderError::invalid("OpenRouter tool names conflict"));
                }
                let mut descriptor = json!({"name":wire,"description":function.description,
                    "parameters":self.family.parameters(&function.parameters)?});
                if function.strict {
                    descriptor["strict"] = true.into();
                }
                tools.push(json!({"type":"function","function":descriptor}));
            }
        }
        Ok(tools)
    }

    /// Render a settled reply with its native reasoning, then its results.
    fn assistant(
        &self,
        reply: &ModelReply,
        results: &[ToolResult],
        files: Option<&Files>,
        messages: &mut Vec<Value>,
    ) -> Result<(), ProviderError> {
        let mut message = Map::new();
        message.insert("role".into(), "assistant".into());
        message.insert("content".into(), reply.text.as_str().into());
        let mut reasoning = false;
        if !reply.replay.is_null() {
            let native = self.scope().open(&reply.replay)?;
            if native.get("id").and_then(Value::as_str) != Some(reply.id.as_str()) {
                return Err(ProviderError::invalid(
                    "OpenRouter replay belongs to another reply",
                ));
            }
            for key in SCALAR_REASONING_FIELDS
                .into_iter()
                .chain([REASONING_DETAILS])
            {
                if let Some(value) = native.get(key).filter(|value| !value.is_null()) {
                    message.insert(key.into(), value.clone());
                    reasoning = true;
                }
            }
        }
        if !reasoning {
            self.family.without_reasoning(&mut message);
        }
        let mut wire_calls = Vec::new();
        let mut outputs = Vec::new();
        let mut attached = Vec::new();
        for (call, result) in settled_calls(reply, results)? {
            // Another model's free-form input reads as the one string a
            // free-form tool takes when offered as a function.
            let arguments = match &call.input {
                ToolInput::Function { arguments } => arguments.clone(),
                ToolInput::Custom { input } => {
                    Value::Object(syzygy_runtime_contracts::model::freeform_object(input))
                        .to_string()
                }
            };
            // A call the model made to a tool it was not offered keeps the
            // name the model used.
            let name = match &call.namespace {
                Some(namespace) => self.naming.wire(namespace, &call.name),
                None => call.name.clone(),
            };
            wire_calls.push(json!({"type":"function","id":call.call_id,
                "function":{"name":name,"arguments":arguments}}));
            // A tool message takes text alone: data is its JSON text, and a
            // failed call says so in its own text. Its images and documents
            // follow the tool messages in a user message.
            let text = |part: &Part| {
                matches!(
                    part,
                    Part::Text { .. }
                        | Part::TaskPayload { .. }
                        | Part::Json { .. }
                        | Part::ToolReference { .. }
                )
            };
            let content: Vec<String> = result
                .output
                .parts
                .iter()
                .map(|part| match text(part) {
                    true => part.to_text(),
                    false => "[attached below]".to_owned(),
                })
                .collect();
            outputs.push(json!({"role":"tool","tool_call_id":call.call_id,
                "content":content.join("\n")}));
            let media: Vec<Part> = result
                .output
                .parts
                .iter()
                .filter(|part| !text(part))
                .cloned()
                .collect();
            if !media.is_empty() {
                let mut parts = vec![Part::Text {
                    text: format!("Attached by the result of call {}:", call.call_id),
                }];
                parts.extend(media);
                attached.extend(parts);
            }
        }
        if !wire_calls.is_empty() {
            message.insert("tool_calls".into(), wire_calls.into());
        }
        messages.push(Value::Object(message));
        messages.extend(outputs);
        if !attached.is_empty() {
            messages.push(json!({"role":"user","content":content(&attached, files)?}));
        }
        Ok(())
    }

    fn evidence(&self, body: &Value) -> Value {
        let mut fields = Map::new();
        let choice = &body["choices"][0];
        let metadata = [
            ("id", &body["id"]),
            ("served_model", &body["model"]),
            ("upstream_provider", &body["provider"]),
            (
                "finish_reason",
                body.get("finish_reason")
                    .unwrap_or(&choice["finish_reason"]),
            ),
            ("usage", &body["usage"]),
        ];
        for (key, value) in metadata {
            if !value.is_null() {
                fields.insert(key.into(), value.clone());
            }
        }
        for key in SCALAR_REASONING_FIELDS
            .into_iter()
            .chain([REASONING_DETAILS])
        {
            if let Some(value) = choice["message"].get(key) {
                fields.insert(key.into(), value.clone());
            }
        }
        self.scope().seal(fields)
    }

    fn usage(&self, value: &Value) -> Option<syzygy_runtime_contracts::model::TokenUsage> {
        let mut usage = token_usage(value).unwrap_or_default();
        if self.dialect == Dialect::OpenRouter {
            usage.cost_usd_nanos = value["cost"]
                .as_f64()
                .map(|usd| (usd * 1e9).round())
                .filter(|n| (0.0..u64::MAX as f64).contains(n))
                .map(|n| n as u64);
        }
        usage.normalized()
    }

    /// Preserve the provider's final reason even if the transport failed
    /// after that event but before [DONE].
    pub fn failure(&self, error: ProviderError, body: Value) -> ProviderError {
        let evidence = self.evidence(&body);
        let error = match evidence["finish_reason"].as_str().and_then(finish_outcome) {
            Some(ProviderOutcome::Filtered) => {
                ProviderError::filtered("OpenRouter's upstream provider withheld the reply")
            }
            Some(ProviderOutcome::Truncated) => {
                ProviderError::truncated("OpenRouter reached the output limit")
            }
            _ => error,
        };
        error
            .with_usage(self.usage(&body["usage"]))
            .with_evidence(evidence)
    }

    /// Only a normally finished answer can offer calls. A length limit or
    /// filter may leave text and calls that look complete.
    pub fn reply(&self, completion: StreamCompletion) -> Result<ModelReply, ProviderError> {
        let body = completion.body;
        let choice = &body["choices"][0];
        if !matches!(
            choice["finish_reason"].as_str().and_then(finish_outcome),
            Some(ProviderOutcome::Completed)
        ) {
            return Err(self.failure(
                ProviderError::transient("OpenRouter ended without a complete answer or tool call"),
                body,
            ));
        }
        self.completed(&body)
            .map_err(|error| self.failure(error, body))
    }

    /// A call to a tool the request did not offer keeps the model's name
    /// and no namespace, so the host can tell the model.
    fn completed(&self, body: &Value) -> Result<ModelReply, ProviderError> {
        let invalid = ProviderError::invalid;
        let id = body["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| invalid("missing OpenRouter completion identity"))?;
        let choice = &body["choices"][0];
        let native = &choice["message"];
        let text = native["content"].as_str().unwrap_or_default();
        let field = |value: &Value, key| {
            value[key]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| invalid("incomplete OpenRouter tool call"))
        };
        let mut calls = Vec::new();
        for call in native["tool_calls"]
            .as_array()
            .ok_or_else(|| invalid("invalid OpenRouter tool calls"))?
        {
            let function = &call["function"];
            let wire = field(function, "name")?;
            let (namespace, name) = match self.names.get(&wire) {
                Some((namespace, name)) => (
                    Some(namespace.clone()).filter(|n| !n.is_empty()),
                    name.clone(),
                ),
                None => (None, wire),
            };
            calls.push(ToolCall {
                assignment: None,
                call_id: field(call, "id")?,
                namespace,
                name,
                input: ToolInput::Function {
                    arguments: field(function, "arguments")?,
                },
            });
        }
        if choice["finish_reason"] == "tool_calls" && calls.is_empty() {
            return Err(invalid(
                "OpenRouter finished with tool calls but supplied none",
            ));
        }
        Ok(ModelReply {
            id: id.to_owned(),
            text: text.to_owned(),
            calls,
            usage: self.usage(&body["usage"]).map(Box::new),
            replay: self.evidence(body),
        })
    }
}

/// Options shared by the native request and the host's parameter preview.
pub fn routing_parameters(effort: Option<&str>, upstream: Option<&str>) -> Map<String, Value> {
    let mut body = Map::new();
    if let Some(effort) = effort {
        body.insert("reasoning".into(), json!({"effort":effort}));
    }
    // Without `require_parameters`, OpenRouter may route to an upstream that
    // silently ignores the reasoning effort.
    let mut routing = Map::new();
    if let Some(upstream) = upstream {
        routing.insert("only".into(), json!([upstream]));
        routing.insert("allow_fallbacks".into(), false.into());
    }
    if effort.is_some() || upstream.is_some() {
        routing.insert("require_parameters".into(), true.into());
        body.insert("provider".into(), routing.into());
    }
    body
}
