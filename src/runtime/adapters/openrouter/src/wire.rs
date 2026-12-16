//! The chat completions wire: tool names, the exact request body, replay of
//! settled replies, and reading a completed response.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use syzygy_provider_projection::{
    REASONING_DETAILS, SCALAR_REASONING_FIELDS, StreamCompletion, token_usage,
};
use syzygy_runtime_contracts::model::{
    ModelItem, ModelReply, OutputFormat, ProviderError, ReplayScope, RequestOptions, Tool,
    ToolCall, ToolChoice, ToolInput, ToolOutput, ToolResult, settled_calls,
};

use crate::{PROVIDER, Settings, ToolNames, family::Family};

/// What reading a completion needs: the model and connection that scope its
/// replay evidence, and the request's tools by wire name.
pub(crate) struct Catalog {
    model: String,
    connection: String,
    naming: ToolNames,
    family: Family,
    names: HashMap<String, (String, String)>,
}

impl ToolNames {
    /// The name a tool goes by on the wire, where there are no namespaces.
    fn wire(self, namespace: &str, name: &str) -> String {
        match self {
            Self::Flat => name.to_owned(),
            Self::Namespaced => {
                // Readable when unambiguous; a stable digest when the joined
                // name would be ambiguous or too long.
                let readable = format!("{namespace}__{name}");
                if readable.len() <= 64
                    && !namespace.contains("__")
                    && !name.contains("__")
                    && !namespace.ends_with('_')
                    && !name.starts_with('_')
                {
                    return readable;
                }
                let digest = format!("{:x}", Sha256::digest(format!("{namespace}/{name}")));
                format!("tool_{}", &digest[..59])
            }
        }
    }
}

/// The exact request body for a response to `history`, and the catalogue that
/// reads the response. Options were checked against the provider's
/// capabilities, so every tool is a function tool.
pub(crate) fn prepare(
    model: &str,
    connection: &str,
    settings: &Settings,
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
        model: model.into(),
        connection: connection.into(),
        naming: settings.tool_names,
        family: Family::of(model),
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
            ModelItem::User(text) => messages.push(json!({"role":"user","content":text})),
            ModelItem::Assistant { reply, results } => {
                catalog.assistant(reply, results, &mut messages)?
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
    if let Some(effort) = &options.reasoning_effort {
        body["reasoning"] = json!({"effort":effort});
    }
    // Without `require_parameters`, OpenRouter may route to an upstream that
    // silently ignores the reasoning effort.
    let mut routing = Map::new();
    if let Some(upstream) = &settings.upstream {
        routing.insert("only".into(), json!([upstream]));
        routing.insert("allow_fallbacks".into(), false.into());
    }
    if options.reasoning_effort.is_some() || settings.upstream.is_some() {
        routing.insert("require_parameters".into(), true.into());
        body["provider"] = routing.into();
    }
    Ok((catalog, body.to_string()))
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
            provider: PROVIDER,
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
        } else if !reply.calls.is_empty() {
            return Err(ProviderError::invalid(
                "tool calls require native OpenRouter replay evidence",
            ));
        }
        if !reasoning {
            self.family.without_reasoning(&mut message);
        }
        let mut wire_calls = Vec::new();
        let mut outputs = Vec::new();
        for (call, result) in settled_calls(reply, results)? {
            let ToolInput::Function { arguments } = &call.input else {
                return Err(ProviderError::invalid("unsupported OpenRouter tool input"));
            };
            // A call the model made to a tool it was not offered keeps the
            // name the model used.
            let name = match &call.namespace {
                Some(namespace) => self.naming.wire(namespace, &call.name),
                None => call.name.clone(),
            };
            wire_calls.push(json!({"type":"function","id":call.call_id,
                "function":{"name":name,"arguments":arguments}}));
            let content = match &result.output {
                ToolOutput::Text(text) => text.clone(),
                ToolOutput::Content(parts) => Value::Array(parts.clone()).to_string(),
            };
            outputs.push(json!({"role":"tool","tool_call_id":call.call_id,"content":content}));
        }
        if !wire_calls.is_empty() {
            message.insert("tool_calls".into(), wire_calls.into());
        }
        messages.push(Value::Object(message));
        messages.extend(outputs);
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

    /// Preserve the provider's final reason even if the transport failed
    /// after that event but before [DONE].
    pub(crate) fn failure(&self, error: ProviderError, body: Value) -> ProviderError {
        let evidence = self.evidence(&body);
        let error = match evidence["finish_reason"].as_str() {
            Some("content_filter") => {
                ProviderError::filtered("OpenRouter's upstream provider withheld the reply")
            }
            Some("length") => ProviderError::truncated("OpenRouter reached the output limit"),
            _ => error,
        };
        error
            .with_usage(token_usage(&body["usage"]))
            .with_evidence(evidence)
    }

    /// Only a normally finished answer can offer calls. A length limit or
    /// filter may leave text and calls that look complete.
    pub(crate) fn reply(&self, completion: StreamCompletion) -> Result<ModelReply, ProviderError> {
        let body = completion.body;
        let choice = &body["choices"][0];
        if !matches!(
            choice["finish_reason"].as_str(),
            Some("stop" | "tool_calls")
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
                Some((namespace, name)) => (Some(namespace.clone()), name.clone()),
                None => (None, wire),
            };
            calls.push(ToolCall {
                call_id: field(call, "id")?,
                namespace,
                name,
                input: ToolInput::Function {
                    arguments: field(function, "arguments")?,
                },
            });
        }
        Ok(ModelReply {
            id: id.to_owned(),
            text: text.to_owned(),
            calls,
            usage: token_usage(&body["usage"]).map(Box::new),
            replay: self.evidence(body),
        })
    }
}
