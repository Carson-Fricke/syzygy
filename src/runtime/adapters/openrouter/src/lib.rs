//! OpenRouter chat completions for the portable conversation runtime.

use std::{
    collections::{HashMap, VecDeque},
    io::Read,
    sync::Arc,
    time::Duration,
};

use reqwest::{
    blocking::{Client, Response},
    header,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use syzygy_provider_projection::{
    CompletionStream, REASONING_DETAILS, SCALAR_REASONING_FIELDS, SseDecoder, StreamCompletion,
    http_failure, is_event_stream, retry_after,
};
use syzygy_runtime_contracts::model::{
    Capabilities, Frame, FrameStream, ModelItem, ModelReply, Provider, ProviderError, ReplayScope,
    Tool, ToolCall, ToolInput, ToolNamespace, ToolOutput, ToolResult, checked_stream,
    settled_calls,
};

const ENDPOINT: &str = "https://openrouter.ai/api/v1/chat/completions";
const PROVIDER: &str = "openrouter";
const STREAM_LIMIT: usize = 32 * 1024 * 1024;
const CAPABILITIES: Capabilities = Capabilities {
    custom_tools: false,
};

pub struct OpenRouter {
    http: Client,
    endpoint: String,
    instructions: String,
    reasoning_effort: Option<String>,
    tools: Vec<Value>,
    catalog: Arc<Catalog>,
}

/// What reading a completion needs: the model and connection that scope its
/// replay evidence, and the advertised tools by wire name.
struct Catalog {
    model: String,
    connection: String,
    names: HashMap<String, (String, String)>,
}

/// Map namespaces onto chat completions' single function name. Preserve readable
/// names when unambiguous; keep longer or ambiguous names stable across runs.
fn wire_name(namespace: &str, name: &str) -> String {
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

/// A local, credential-free binding for resumable chats. Rotating the key
/// changes the binding even if both keys belong to the same account.
fn connection(api_key: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"syzygy:openrouter:api-key:v1\0");
    digest.update(api_key.as_bytes());
    format!("{:x}", digest.finalize())
}

impl OpenRouter {
    pub fn new(
        api_key: &str,
        model: &str,
        tools: &[ToolNamespace],
        instructions: &str,
        reasoning_effort: Option<&str>,
    ) -> Result<Self, ProviderError> {
        if api_key.trim().is_empty() {
            return Err(ProviderError::auth("OpenRouter needs an API key"));
        }
        if model.trim().is_empty() {
            return Err(ProviderError::invalid("OpenRouter needs a model"));
        }
        let functions = tools.iter().flat_map(|group| {
            group.tools.iter().filter_map(move |tool| match tool {
                Tool::Function(function) => Some((group, function)),
                Tool::Custom { .. } => None,
            })
        });
        let mut schemas = Vec::new();
        let mut names = HashMap::new();
        for (group, function) in functions {
            let alias = wire_name(&group.name, &function.name);
            if names
                .insert(alias.clone(), (group.name.clone(), function.name.clone()))
                .is_some()
            {
                return Err(ProviderError::invalid("OpenRouter tool names conflict"));
            }
            schemas.push(json!({"type":"function","function":{
                "name":alias,"description":function.description,
                "parameters":function.parameters,"strict":function.strict
            }}));
        }
        let mut authorization = header::HeaderValue::from_str(&format!("Bearer {api_key}"))
            .map_err(|_| ProviderError::auth("invalid OpenRouter API key"))?;
        authorization.set_sensitive(true);
        let mut headers = header::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, authorization);
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("text/event-stream"),
        );
        let http = Client::builder()
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(600))
            .build()
            .map_err(|error| ProviderError::invalid(format!("OpenRouter client: {error}")))?;
        let provider = Self {
            http,
            endpoint: ENDPOINT.into(),
            instructions: instructions.into(),
            reasoning_effort: reasoning_effort.map(str::to_owned),
            tools: schemas,
            catalog: Arc::new(Catalog {
                model: model.into(),
                connection: connection(api_key),
                names,
            }),
        };
        provider.capabilities().check(tools)?;
        Ok(provider)
    }

    fn request(&self, history: &[ModelItem]) -> Result<Value, ProviderError> {
        if history.is_empty() {
            return Err(ProviderError::invalid("empty conversation"));
        }
        let mut messages = Vec::new();
        if !self.instructions.is_empty() {
            messages.push(json!({"role":"system","content":self.instructions}));
        }
        for item in history {
            match item {
                ModelItem::Developer(text) => {
                    messages.push(json!({"role":"system","content":text}))
                }
                ModelItem::User(text) => messages.push(json!({"role":"user","content":text})),
                ModelItem::Assistant { reply, results } => {
                    self.catalog.assistant(reply, results, &mut messages)?
                }
            }
        }
        let mut request = json!({"model":self.catalog.model,"messages":messages,"stream":true});
        if !self.tools.is_empty() {
            request["tools"] = json!(self.tools);
        }
        if let Some(effort) = &self.reasoning_effort {
            request["reasoning"] = json!({"effort":effort});
        }
        Ok(request)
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

    /// Render a settled reply with its native reasoning, then its results.
    fn assistant(
        &self,
        reply: &ModelReply,
        results: &[ToolResult],
        messages: &mut Vec<Value>,
    ) -> Result<(), ProviderError> {
        let mut message = json!({"role":"assistant","content":reply.text});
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
                if let Some(value) = native.get(key) {
                    message[key] = value.clone();
                }
            }
        } else if !reply.calls.is_empty() {
            return Err(ProviderError::invalid(
                "tool calls require native OpenRouter replay evidence",
            ));
        }
        let mut wire_calls = Vec::new();
        let mut outputs = Vec::new();
        for (call, result) in settled_calls(reply, results)? {
            let ToolInput::Function { arguments } = &call.input else {
                return Err(ProviderError::invalid("unsupported OpenRouter tool input"));
            };
            let namespace = call
                .namespace
                .as_deref()
                .ok_or_else(|| ProviderError::invalid("missing OpenRouter tool namespace"))?;
            wire_calls.push(json!({"type":"function","id":call.call_id,
                "function":{"name":wire_name(namespace, &call.name),"arguments":arguments}}));
            let content = match &result.output {
                ToolOutput::Text(text) => text.clone(),
                ToolOutput::Content(parts) => Value::Array(parts.clone()).to_string(),
            };
            outputs.push(json!({"role":"tool","tool_call_id":call.call_id,"content":content}));
        }
        if !wire_calls.is_empty() {
            message["tool_calls"] = wire_calls.into();
        }
        messages.push(message);
        messages.extend(outputs);
        Ok(())
    }

    fn reply(&self, completion: StreamCompletion) -> Result<ModelReply, ProviderError> {
        let invalid = ProviderError::invalid;
        let body = completion.body;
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
            let (namespace, name) = self
                .names
                .get(&field(function, "name")?)
                .ok_or_else(|| invalid("OpenRouter requested an unadvertised tool"))?;
            calls.push(ToolCall {
                call_id: field(call, "id")?,
                namespace: Some(namespace.clone()),
                name: name.clone(),
                input: ToolInput::Function {
                    arguments: field(function, "arguments")?,
                },
            });
        }
        match choice["finish_reason"].as_str() {
            Some("stop") if !text.is_empty() || !calls.is_empty() => (),
            Some("tool_calls") if !calls.is_empty() => (),
            _ => {
                return Err(ProviderError::rejected(
                    "OpenRouter ended without a complete answer or tool call",
                ));
            }
        }
        let mut fields = Map::from_iter([("id".into(), json!(id))]);
        if let Some(usage) = body.get("usage") {
            fields.insert("usage".into(), usage.clone());
        }
        for key in SCALAR_REASONING_FIELDS
            .into_iter()
            .chain([REASONING_DETAILS])
        {
            if let Some(value) = native.get(key) {
                fields.insert(key.into(), value.clone());
            }
        }
        Ok(ModelReply {
            id: id.to_owned(),
            text: text.to_owned(),
            calls,
            replay: self.scope().seal(fields),
        })
    }
}

impl Provider for OpenRouter {
    fn connection(&self) -> &str {
        &self.catalog.connection
    }

    fn capabilities(&self) -> Capabilities {
        CAPABILITIES
    }

    fn stream(&mut self, history: &[ModelItem]) -> Result<FrameStream, ProviderError> {
        let request = self.request(history)?;
        let response = self
            .http
            .post(&self.endpoint)
            .json(&request)
            .send()
            .map_err(|error| ProviderError::transient(format!("OpenRouter: {error}")))?;
        let status = response.status();
        if !status.is_success() {
            let header = response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok());
            return Err(http_failure(
                status.as_u16(),
                retry_after(header),
                "OpenRouter refused the request",
            ));
        }
        let media = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok());
        if !media.is_some_and(is_event_stream) {
            return Err(ProviderError::invalid(
                "OpenRouter response is not an SSE stream",
            ));
        }
        let frames = Frames {
            response,
            catalog: Arc::clone(&self.catalog),
            decoder: SseDecoder::default(),
            completion: CompletionStream::default(),
            pending: VecDeque::new(),
            received: 0,
            eof: false,
            done: false,
        };
        Ok(checked_stream(history, frames))
    }
}

/// Frames pulled from one streamed completion. Dropping it closes the response.
struct Frames {
    response: Response,
    catalog: Arc<Catalog>,
    decoder: SseDecoder,
    completion: CompletionStream,
    pending: VecDeque<Frame>,
    received: usize,
    eof: bool,
    done: bool,
}

impl Iterator for Frames {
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
                return Some(Err(error));
            }
        }
    }
}

impl Frames {
    /// Decode the next SSE event, queueing its deltas and any completed reply.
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
                "OpenRouter stream ended before [DONE]",
            ));
        }
        let mut buffer = [0u8; 8192];
        let count = self
            .response
            .read(&mut buffer)
            .map_err(|error| ProviderError::transient(format!("OpenRouter stream: {error}")))?;
        self.received += count;
        if self.received > STREAM_LIMIT {
            return Err(ProviderError::invalid(
                "OpenRouter stream exceeds its byte limit",
            ));
        }
        self.eof = count == 0;
        self.decoder.push(&buffer[..count])?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/unit/provider.rs"]
mod tests;
