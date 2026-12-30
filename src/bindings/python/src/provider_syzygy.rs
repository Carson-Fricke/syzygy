//! Run the host's projected provider messages through a Syzygy provider, and turn
//! its frames back into the host's model events. The ChatGPT and OpenRouter
//! providers share this.

use std::sync::{Mutex, PoisonError};

use pyo3::prelude::*;
use runtime::contracts::{
    OutputChannel,
    model::{
        Frame, FrameStream, FunctionTool, ModelItem, ModelReply, OutputFormat, ProviderError, Tool,
        ToolCall, ToolChoice, ToolInput, ToolNamespace, ToolOutput, ToolResult,
    },
};
use serde_json::{Value, json};

use crate::{contracts::PyOutputDelta, invalid_input, json_codec::canonical_json};

/// The namespace the host's flat tool names travel in.
pub(crate) fn namespace() -> &'static str {
    crate::binding().tool_namespace
}
/// The continuation field holding a reply's sealed Syzygy replay evidence,
/// for every Syzygy provider.
pub(crate) const REPLAY: &str = "responses_replay";

pub(crate) fn json_value(value: &Bound<'_, PyAny>) -> PyResult<Value> {
    serde_json::from_slice(canonical_json(value)?.as_bytes()).map_err(invalid_input)
}

/// Projected provider messages as Syzygy's settled history.
pub(crate) fn history(messages: &Bound<'_, PyAny>) -> PyResult<Vec<ModelItem>> {
    let mut items = Vec::new();
    for message in messages.try_iter()? {
        let message = message?;
        let text = message.getattr("content")?.extract::<String>()?;
        match message.getattr("role")?.extract::<String>()?.as_str() {
            "system" => items.push(ModelItem::Developer(text)),
            "user" => items.push(ModelItem::user(text)),
            "assistant" => {
                let retained = message.getattr("continuation")?;
                let native: Option<String> = if retained.is_none() {
                    None
                } else {
                    retained.call_method1("get", (REPLAY,))?.extract()?
                };
                let replay: Value = native
                    .map(|s| serde_json::from_str(&s))
                    .transpose()
                    .map_err(invalid_input)?
                    .unwrap_or(Value::Null);
                let mut calls = Vec::new();
                for call in message.getattr("tool_calls")?.try_iter()? {
                    let call = call?;
                    calls.push(ToolCall {
                        assignment: None,
                        call_id: call.getattr("id")?.extract()?,
                        namespace: Some(namespace().into()),
                        name: call.getattr("name")?.extract()?,
                        input: ToolInput::Function {
                            arguments: call.getattr("arguments")?.extract()?,
                        },
                    });
                }
                let id = replay["id"].as_str().unwrap_or_default().to_owned();
                items.push(ModelItem::Assistant {
                    reply: ModelReply {
                        id,
                        text,
                        calls,
                        usage: None,
                        replay,
                    },
                    results: Vec::new(),
                });
            }
            "tool" => {
                let Some(ModelItem::Assistant { results, .. }) = items.last_mut() else {
                    return Err(invalid_input(
                        "tool result is outside its projected call group",
                    ));
                };
                results.push(ToolResult {
                    call_id: message.getattr("tool_call_id")?.extract()?,
                    output: ToolOutput::text(text),
                });
            }
            _ => return Err(invalid_input("unknown projected provider message role")),
        }
    }
    Ok(items)
}

/// the host's tool descriptors as one namespace of function tools.
pub(crate) fn tool_catalog(tools: Option<&Bound<'_, PyAny>>) -> PyResult<Vec<ToolNamespace>> {
    let mut functions = Vec::new();
    if let Some(tools) = tools.filter(|tools| !tools.is_none()) {
        for tool in tools.try_iter()? {
            let function = tool?.get_item("function")?;
            // A descriptor without parameters accepts any arguments object, as
            // the tool registry reads it.
            let parameters = function.call_method1("get", ("parameters",))?;
            let parameters = if parameters.is_none() {
                json!({"type": "object", "properties": {}})
            } else {
                json_value(&parameters)?
            };
            functions.push(Tool::Function(FunctionTool {
                name: function.get_item("name")?.extract()?,
                description: function
                    .call_method1("get", ("description", ""))?
                    .extract()?,
                parameters,
                strict: function.call_method1("get", ("strict", false))?.extract()?,
            }));
        }
    }
    if functions.is_empty() {
        return Ok(Vec::new());
    }
    Ok(vec![ToolNamespace {
        name: namespace().into(),
        description: "Tools available in the current session".into(),
        tools: functions,
    }])
}

/// The reply shape a chat-completions style `response_format` asks for.
pub(crate) fn output_format(format: Option<&Bound<'_, PyAny>>) -> PyResult<Option<OutputFormat>> {
    let Some(format) = format.filter(|f| !f.is_none()) else {
        return Ok(None);
    };
    let format = json_value(format)?;
    // An empty format asks for no particular shape.
    if format.as_object().is_some_and(serde_json::Map::is_empty) {
        return Ok(None);
    }
    let shape = match format.get("type").and_then(Value::as_str) {
        Some("text") => OutputFormat::Text,
        Some("json_object") => OutputFormat::JsonObject,
        Some("json_schema") => {
            let definition = format
                .get("json_schema")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid_input("missing json_schema response format"))?;
            if let Some(field) = definition.keys().find(|field| {
                !matches!(field.as_str(), "name" | "description" | "schema" | "strict")
            }) {
                return Err(invalid_input(format!(
                    "unsupported json_schema response format field: {field}"
                )));
            }
            let text = |field: &str| {
                definition
                    .get(field)
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            };
            OutputFormat::JsonSchema {
                name: text("name").ok_or_else(|| invalid_input("missing json_schema name"))?,
                description: text("description"),
                schema: definition
                    .get("schema")
                    .cloned()
                    .ok_or_else(|| invalid_input("missing json_schema schema"))?,
                strict: definition.get("strict").and_then(Value::as_bool),
            }
        }
        _ => return Err(invalid_input("unsupported Responses text format")),
    };
    Ok(Some(shape))
}

/// Whether completion options forbid tool calls.
pub(crate) fn tool_choice(options: Option<&Bound<'_, PyAny>>) -> PyResult<ToolChoice> {
    Ok(match options {
        Some(options) if !options.getattr("allow_tool_calls")?.is_truthy()? => ToolChoice::None,
        _ => ToolChoice::Auto,
    })
}

/// Sends a prepared request, without the GIL.
pub(crate) type Request = Box<dyn FnOnce() -> Result<FrameStream, ProviderError> + Send>;
/// Finishes preparing a request with the GIL, for steps that need Python.
pub(crate) type Prepare = Box<dyn FnOnce(Python<'_>) -> PyResult<Request> + Send>;
/// Builds the host's completion from a reply and the reasoning streamed before it.
pub(crate) type Finish = Box<
    dyn for<'py> Fn(Python<'py>, ModelReply, &str) -> PyResult<Bound<'py, PyAny>> + Send + Sync,
>;
/// Raises a provider failure as the host's exception.
pub(crate) type Fail = fn(Python<'_>, ProviderError) -> PyErr;

/// the host's model events from one Syzygy provider response: output deltas, then
/// one completion.
#[pyclass(module = "syzygy")]
pub(crate) struct ModelStream {
    prepare: Mutex<Option<Prepare>>,
    active: Mutex<Option<FrameStream>>,
    finish: Finish,
    fail: Fail,
    reasoning: String,
}

impl ModelStream {
    pub(crate) fn new(prepare: Prepare, finish: Finish, fail: Fail) -> Self {
        Self {
            prepare: Mutex::new(Some(prepare)),
            active: Mutex::new(None),
            finish,
            fail,
            reasoning: String::new(),
        }
    }
}

#[pymethods]
impl ModelStream {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__<'py>(&mut self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyAny>>> {
        let prepare = self
            .prepare
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(prepare) = prepare {
            let request = prepare(py)?;
            let frames = py.detach(request).map_err(|error| (self.fail)(py, error))?;
            *self
                .active
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner) = Some(frames);
        }
        let active = self
            .active
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(frames) = active.as_mut() else {
            return Ok(None);
        };
        match py.detach(|| frames.next()) {
            Some(Ok(Frame::Delta(delta))) => {
                if delta.channel == OutputChannel::Reasoning {
                    self.reasoning.push_str(&delta.text);
                }
                Ok(Some(Bound::new(py, PyOutputDelta(delta))?.into_any()))
            }
            Some(Ok(Frame::Completed(reply))) => {
                active.take();
                (self.finish)(py, reply, &self.reasoning).map(Some)
            }
            Some(Err(error)) => {
                active.take();
                Err((self.fail)(py, error))
            }
            None => {
                active.take();
                Ok(None)
            }
        }
    }

    fn close(&mut self) {
        self.prepare
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        self.active
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}
