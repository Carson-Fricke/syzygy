//! Model providers for the engine. `NativeSessionAdapter` serves a
//! conversation's model: Syzygy's OpenRouter and ChatGPT providers as they
//! are, or any Python object with the host's provider port, such as a test's
//! scripted provider. A Python provider's `stream(messages=..., tools=...)`
//! gets the request as the host's provider messages (the instructions as a
//! system message, then the history, each tool group as an assistant
//! message with its calls followed by one tool message per result) and
//! yields output deltas, then one `ModelCompletion` or outgoing
//! `SessionMessage`.

use std::sync::{Arc, Mutex, PoisonError};

use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyDict, PyList, PyTuple},
};
use runtime::contracts::{
    MessageDirection,
    model::{
        Frame, FrameStream, ModelItem, ModelReply, Part, ProviderError, RequestOptions, Support,
        Tool, ToolCall, ToolInput, Transport,
    },
    model::{TokenUsage, checked_stream},
};
use serde_json::{Value, json};

use crate::{
    contracts::PyOutputDelta,
    copy_payload, invalid_input,
    json_codec::{to_python, to_value},
    messages::{MessageContent, SessionMessage, ToolRequest},
    native, provider_chatgpt, provider_openrouter,
    provider_syzygy::{REPLAY, namespace, output_format},
};

/// Every option a Python provider can be asked for.
const PYTHON_SUPPORT: Support = {
    let mut support = Support::basic();

    support.freeform_tools = false;
    support.tool_choice = true;
    support.max_output_tokens = true;
    support.json_output = true;
    support
};

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A provider failure from the exception a Python provider raised: the host's
/// `ProviderRejectedError` (with its status, retry delay and whether it is
/// recoverable) or `ProviderUnreachableError`. Any other exception is a
/// runtime fault, named by its text (or its type when it has none); its
/// traceback is reported where Python reports what it cannot raise.
pub(crate) fn provider_error(py: Python<'_>, error: PyErr) -> ProviderError {
    let value = error.value(py);
    let name = error
        .get_type(py)
        .name()
        .map(|name| name.to_string())
        .unwrap_or_default();
    let message = value.str().map(|text| text.to_string()).unwrap_or_default();
    let attribute = |key: &str| value.getattr(key).ok().filter(|value| !value.is_none());
    let usage = || {
        attribute("usage")
            .and_then(|v| to_value(&v).ok())
            .and_then(|v| serde_json::from_value::<TokenUsage>(v).ok())
            .and_then(TokenUsage::normalized)
    };
    if name == "ProviderUnreachableError" {
        return ProviderError::disconnected(message).with_usage(usage());
    }
    if name == "ProviderRejectedError" {
        let status = attribute("status").and_then(|status| status.extract::<u16>().ok());
        let recoverable = attribute("recoverable")
            .and_then(|value| value.is_truthy().ok())
            .unwrap_or(false);
        let outcome = attribute("outcome").and_then(|v| v.extract::<String>().ok());
        let mut failure = if outcome.as_deref() == Some("filtered") {
            ProviderError::filtered(message)
        } else if outcome.as_deref() == Some("truncated") {
            ProviderError::truncated(message)
        } else if recoverable {
            let retry_after = attribute("retry_after")
                .and_then(|delay| delay.extract::<f64>().ok())
                .and_then(|delay| std::time::Duration::try_from_secs_f64(delay).ok());
            ProviderError::new(
                runtime::contracts::model::ErrorKind::Transient { retry_after },
                message,
            )
        } else {
            ProviderError::rejected(message)
        };
        if let Some(status) = status {
            failure = failure.with_status(status);
        }
        return failure.with_usage(usage());
    }
    error.write_unraisable(py, None);
    ProviderError::fault(if message.is_empty() { name } else { message })
}

/// The provider messages for a request, as the host's Python providers read it.
fn provider_messages<'py>(
    py: Python<'py>,
    history: &[ModelItem],
    options: &RequestOptions,
) -> PyResult<Bound<'py, PyTuple>> {
    let module = native(py)?;
    let message = module.getattr("ProviderMessage")?;
    let call = module.getattr("ToolCall")?;
    let mut messages = Vec::with_capacity(history.len() + 1);
    if let Some(instructions) = &options.instructions {
        messages.push(message.call1(("system", instructions))?);
    }
    for item in history {
        match item {
            ModelItem::Developer(text) => messages.push(message.call1(("system", text))?),
            ModelItem::Reasoning(_) => {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "a Python provider takes one reasoning effort per request",
                ));
            }
            // A provider message takes text alone: media as notes naming it.
            ModelItem::User(parts) => {
                let text: Vec<String> = parts.iter().map(Part::to_text).collect();
                messages.push(message.call1(("user", text.join("\n")))?);
            }
            ModelItem::Assistant { reply, results } => {
                let calls = reply
                    .calls
                    .iter()
                    .map(|requested| {
                        let arguments = match &requested.input {
                            ToolInput::Function { arguments } => arguments,
                            ToolInput::Custom { input } => input,
                        };
                        call.call1((&requested.call_id, &requested.name, arguments))
                    })
                    .collect::<PyResult<Vec<_>>>()?;
                let fields = PyDict::new(py);
                fields.set_item("tool_calls", PyTuple::new(py, calls)?)?;
                match reply.replay.get("fields") {
                    Some(continuation) => {
                        fields.set_item("continuation", to_python(py, continuation)?)?;
                    }
                    // A Python provider's reply without continuation fields.
                    None if reply.replay.get("metadata").is_some() => {}
                    None if !reply.replay.is_null() => {
                        let continuation = PyDict::new(py);
                        continuation.set_item(REPLAY, reply.replay.to_string())?;
                        fields.set_item("continuation", continuation)?;
                    }
                    None => {}
                }
                messages.push(message.call(("assistant", &reply.text), Some(&fields))?);
                // A provider message takes a result as text alone.
                for result in results {
                    let text = result.output.to_text();
                    let fields = PyDict::new(py);
                    fields.set_item("tool_call_id", &result.call_id)?;
                    messages.push(message.call(("tool", text), Some(&fields))?);
                }
            }
        }
    }
    PyTuple::new(py, messages)
}

/// The request's tools as the host's function descriptors.
fn tool_descriptors<'py>(
    py: Python<'py>,
    options: &RequestOptions,
) -> PyResult<Option<Bound<'py, PyList>>> {
    let tools = PyList::empty(py);
    for namespace in &options.tools {
        for tool in &namespace.tools {
            let Tool::Function(function) = tool else {
                return Err(invalid_input("Python providers take function tools only"));
            };
            let mut descriptor = json!({
                "name": function.name,
                "description": function.description,
                "parameters": function.parameters,
            });
            if function.strict {
                descriptor["strict"] = Value::Bool(true);
            }
            tools.append(to_python(
                py,
                &json!({"type": "function", "function": descriptor}),
            )?)?;
        }
    }
    Ok((!tools.is_empty()).then_some(tools))
}

/// A reply cut short or with no usable output.
const UNUSABLE: &str = "provider completion was truncated or contained no answer/tool requests; continue with a smaller actionable step";

/// A Python provider's completion: the reply, and the reasoning it carries
/// that did not stream.
struct Completed {
    reply: ModelReply,
    reasoning: Option<String>,
}

/// The reply a Python provider's completion describes: a `ModelCompletion`
/// or an outgoing `SessionMessage`. Its replay evidence keeps the
/// provider's continuation fields, the provider and model that answered,
/// and the host's completion diagnostics.
fn completed(completion: &Bound<'_, PyAny>) -> PyResult<Result<Completed, ProviderError>> {
    let fresh = || uuid_hex(completion.py());
    if let Ok(message) = completion.cast::<SessionMessage>() {
        let message = &message.get().value;
        if message.direction() != MessageDirection::Outgoing {
            return Err(invalid_input(
                "a provider completes with an outgoing message",
            ));
        }
        let content = message.content();
        let calls = content
            .requests()
            .iter()
            .map(|request| ToolCall {
                call_id: request.id().to_owned(),
                namespace: Some(namespace().into()),
                name: request.name().to_owned(),
                input: ToolInput::Function {
                    arguments: request.arguments().to_owned(),
                },
            })
            .collect::<Vec<_>>();
        let usage = content
            .result()
            .and_then(|v| v.get("usage"))
            .and_then(|v| serde_json::from_value::<TokenUsage>(v.clone()).ok())
            .and_then(TokenUsage::normalized);
        if let Some(result) = content.result() {
            let failure = result.get("failure").filter(|v| !v.is_null());
            let reason = result
                .get("outcome")
                .and_then(Value::as_str)
                .or_else(|| failure?.get("kind")?.as_str());
            if failure.is_some()
                || result.get("interrupted") == Some(&Value::Bool(true))
                || reason.is_some_and(|v| v != "completed")
            {
                let error = match reason {
                    Some("filtered" | "provider_filtered") => {
                        ProviderError::filtered("the provider withheld its reply")
                    }
                    Some("truncated" | "provider_truncated") => ProviderError::truncated(UNUSABLE),
                    _ => ProviderError::rejected("provider returned an interrupted message"),
                };
                return Ok(Err(error.with_usage(usage)));
            }
        }
        if blank(content.text()) && calls.is_empty() {
            return Ok(Err(ProviderError::transient(UNUSABLE).with_usage(usage)));
        }
        let reasoning = content
            .result()
            .and_then(|result| result.get("reasoning"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        return Ok(Ok(Completed {
            reply: ModelReply {
                id: fresh()?,
                text: content.text().to_owned(),
                calls,
                usage: usage.map(Box::new),
                replay: Value::Null,
            },
            reasoning,
        }));
    }
    let message = completion.getattr("message")?;
    let mut calls = Vec::new();
    for call in message.getattr("tool_calls")?.try_iter()? {
        let call = call?;
        calls.push(ToolCall {
            call_id: call.getattr("id")?.extract()?,
            namespace: Some(namespace().into()),
            name: call.getattr("name")?.extract()?,
            input: ToolInput::Function {
                arguments: call.getattr("arguments")?.extract()?,
            },
        });
    }
    let text: String = message.getattr("content")?.extract()?;
    let finish: Option<String> = completion.getattr("finish_reason")?.extract()?;
    let continuation = message.getattr("continuation")?;
    let mut evidence = serde_json::Map::new();
    evidence.insert(
        "provider".into(),
        to_value(&completion.getattr("provider")?)?,
    );
    evidence.insert("model".into(), to_value(&completion.getattr("model")?)?);
    if !continuation.is_none() {
        evidence.insert("fields".into(), to_value(&continuation)?);
    }
    let mut metadata = serde_json::Map::new();
    for key in [
        "model",
        "provider",
        "upstream_provider",
        "generation_id",
        "finish_reason",
        "prompt_tokens",
        "completion_tokens",
    ] {
        metadata.insert(key.into(), to_value(&completion.getattr(key)?)?);
    }
    evidence.insert("metadata".into(), Value::Object(metadata));
    let evidence = Value::Object(evidence);
    let mut counts = completion
        .getattr("usage")
        .ok()
        .and_then(|v| to_value(&v).ok())
        .and_then(|v| serde_json::from_value::<TokenUsage>(v).ok())
        .unwrap_or_default();
    counts.input_tokens = counts
        .input_tokens
        .or_else(|| evidence["metadata"]["prompt_tokens"].as_u64());
    counts.output_tokens = counts
        .output_tokens
        .or_else(|| evidence["metadata"]["completion_tokens"].as_u64());
    let usage = counts.normalized();
    let failure = match finish.as_deref() {
        Some(
            "length"
            | "max_tokens"
            | "max_output_tokens"
            | "model_context_window_exceeded"
            | "truncated",
        ) => Some(ProviderError::truncated(UNUSABLE)),
        Some("content_filter" | "filtered" | "refusal") => {
            Some(ProviderError::filtered("the provider withheld its reply"))
        }
        None
        | Some("stop" | "end_turn" | "tool_calls" | "tool_use" | "completed" | "stop_sequence") => {
            (blank(&text) && calls.is_empty()).then(|| ProviderError::transient(UNUSABLE))
        }
        _ => Some(ProviderError::rejected(
            "provider ended without a complete reply",
        )),
    };
    if let Some(error) = failure {
        return Ok(Err(error.with_usage(usage).with_evidence(evidence)));
    }
    let reasoning: Option<String> = message.getattr("reasoning")?.extract()?;
    let generation = completion.getattr("generation_id")?;
    let id = if generation.is_none() {
        fresh()?
    } else {
        generation.extract()?
    };
    Ok(Ok(Completed {
        reply: ModelReply {
            id,
            text,
            calls,
            usage: usage.map(Box::new),
            replay: evidence,
        },
        reasoning,
    }))
}

fn uuid_hex(py: Python<'_>) -> PyResult<String> {
    py.import("uuid")?
        .call_method0("uuid4")?
        .getattr("hex")?
        .extract()
}

/// Blank as the host judges it: only whitespace and information separators.
fn blank(text: &str) -> bool {
    text.chars()
        .all(|c| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// A Python provider's frames.
struct PythonFrames {
    frames: Option<Py<PyAny>>,
    /// Whether reasoning streamed, so a completion's reasoning is not
    /// repeated.
    reasoned: bool,
    /// The completion, held while its reasoning goes first.
    held: Option<ModelReply>,
}

impl PythonFrames {
    fn close(&mut self, py: Python<'_>) {
        if let Some(frames) = self.frames.take() {
            let frames = frames.bind(py);
            if frames.hasattr("close").unwrap_or(false)
                && let Err(error) = frames.call_method0("close")
            {
                error.write_unraisable(py, None);
            }
        }
    }
}

impl Iterator for PythonFrames {
    type Item = Result<Frame, ProviderError>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(reply) = self.held.take() {
            return Some(Ok(Frame::Completed(reply)));
        }
        Python::attach(|py| {
            let frames = self.frames.as_ref()?.bind(py).clone();
            let frame = match frames.call_method0("__next__") {
                Ok(frame) => frame,
                Err(error) if error.is_instance_of::<pyo3::exceptions::PyStopIteration>(py) => {
                    self.frames = None;
                    return None;
                }
                Err(error) => {
                    self.frames = None;
                    return Some(Err(provider_error(py, error)));
                }
            };
            if let Ok(delta) = frame.cast::<PyOutputDelta>() {
                let delta = delta.get().0.clone();
                self.reasoned |= delta.channel == runtime::contracts::OutputChannel::Reasoning;
                return Some(Ok(Frame::Delta(delta)));
            }
            let completed = completed(&frame);
            self.close(py);
            match completed {
                Err(error) => Some(Err(provider_error(py, error))),
                Ok(Err(rejected)) => Some(Err(rejected)),
                Ok(Ok(done)) => {
                    match done.reasoning.filter(|text| !self.reasoned && !blank(text)) {
                        Some(text) => {
                            self.held = Some(done.reply);
                            Some(Ok(Frame::Delta(runtime::contracts::OutputDelta {
                                channel: runtime::contracts::OutputChannel::Reasoning,
                                text,
                            })))
                        }
                        None => Some(Ok(Frame::Completed(done.reply))),
                    }
                }
            }
        })
    }
}

impl Drop for PythonFrames {
    fn drop(&mut self) {
        if self.frames.is_some() {
            Python::attach(|py| self.close(py));
        }
    }
}

/// A Python object with the host's provider port.
struct PythonProvider {
    provider: Py<PyAny>,
    origin: Option<(String, String)>,
    connection: String,
}

impl Transport for PythonProvider {
    fn model_id(&self) -> Option<&str> {
        self.origin.as_ref().map(|(_, id)| id.as_str())
    }

    fn connection(&self) -> &str {
        &self.connection
    }

    fn support(&self) -> Support {
        PYTHON_SUPPORT
    }

    fn send(
        &self,
        body: runtime::contracts::model::Body,
        account: &runtime::contracts::model::Account,
    ) -> Result<runtime::contracts::model::EventStream, ProviderError> {
        body.frames(account, |history, options| {
            Python::attach(|py| {
                let started = (|| {
                    let fields = PyDict::new(py);
                    fields.set_item("messages", provider_messages(py, history, options)?)?;
                    fields.set_item("role", "primary")?;
                    fields.set_item("tools", tool_descriptors(py, options)?)?;
                    fields.set_item("response_format", response_format(py, options)?)?;
                    let frames = self
                        .provider
                        .bind(py)
                        .call_method("stream", (), Some(&fields))?;
                    frames
                        .try_iter()
                        .map(|iterator| iterator.into_any().unbind())
                })();
                match started {
                    Ok(frames) => Ok(Box::new(PythonFrames {
                        frames: Some(frames),
                        reasoned: false,
                        held: None,
                    }) as FrameStream),
                    Err(error) => Err(provider_error(py, error)),
                }
            })
        })
    }

    /// What the request asks of the Python provider: its tool choice, its
    /// output limit and the tools it offers.
    fn audit(&self, history: &[ModelItem], options: &RequestOptions) -> Option<Value> {
        use runtime::contracts::model::ToolChoice;
        let choice = match options.tool_choice {
            ToolChoice::Auto => "auto",
            ToolChoice::None => "none",
            ToolChoice::Required => "required",
        };
        let tools: Vec<&str> = options
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        Some(json!({
            "tool_choice": choice,
            "max_tokens": options.max_output_tokens,
            "tools": tools,
            "items": history.len(),
        }))
    }
}

fn response_format<'py>(
    py: Python<'py>,
    options: &RequestOptions,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    use runtime::contracts::model::OutputFormat;
    let format = match &options.output_format {
        None => return Ok(None),
        Some(OutputFormat::Text) => json!({"type": "text"}),
        Some(OutputFormat::JsonObject) => json!({"type": "json_object"}),
        Some(OutputFormat::JsonSchema {
            name,
            description,
            schema,
            strict,
        }) => {
            let mut definition = json!({"name": name, "schema": schema});
            if let Some(description) = description {
                definition["description"] = Value::String(description.clone());
            }
            if let Some(strict) = strict {
                definition["strict"] = Value::Bool(*strict);
            }
            json!({"type": "json_schema", "json_schema": definition})
        }
    };
    to_python(py, &format).map(Some)
}

/// A provider that shows the exact body it would send for a request, or
/// why it cannot build one.
pub(crate) trait Wire: Send + Sync {
    fn body(&self, history: &[ModelItem], options: &RequestOptions)
    -> Result<Value, ProviderError>;
}

/// A conversation's model provider, for the engine.
#[pyclass(module = "syzygy", frozen)]
pub(crate) struct NativeSessionAdapter {
    provider: Arc<dyn Transport>,
    wrapped: Py<PyAny>,
    family: Py<PyAny>,
    origin: Option<(String, String)>,
    max_output_tokens: u32,
    parameters: Mutex<Option<Py<PyDict>>>,
    /// The exact bodies a Syzygy provider sends.
    wire: Option<Arc<dyn Wire>>,
}

impl NativeSessionAdapter {
    pub(crate) fn engine_provider(&self) -> Arc<dyn Transport> {
        Arc::clone(&self.provider)
    }

    /// the host's provider messages for a request outside any conversation:
    /// canonical messages projected as a turn projects them, replaying only
    /// what this provider's origin produced, then shaped by the model
    /// family.
    fn prepare<'py>(
        &self,
        messages: &Bound<'py, PyAny>,
        options: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = messages.py();
        let input_mode = match options.filter(|options| !options.is_none()) {
            Some(options) => options.getattr("input_mode")?.extract::<String>()?,
            None => "conversation".to_owned(),
        };
        let projection = crate::provider_projection::project_native_messages(
            messages,
            self.origin.clone(),
            &input_mode,
        )?;
        self.family
            .bind(py)
            .call_method1("prepare_messages", (projection,))
    }

    /// The request options for a request outside any conversation.
    fn request_options(
        &self,
        tools: Option<&Bound<'_, PyAny>>,
        response_format: Option<&Bound<'_, PyAny>>,
        options: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<RequestOptions> {
        let options = options.filter(|options| !options.is_none());
        let max_output_tokens = match options {
            Some(options) => options.getattr("max_output_tokens")?.extract()?,
            None => self.max_output_tokens,
        };
        Ok(RequestOptions {
            tools: crate::provider_syzygy::tool_catalog(tools)?,
            tool_choice: crate::provider_syzygy::tool_choice(options)?,
            max_output_tokens: Some(max_output_tokens),
            output_format: output_format(response_format)?,
            ..RequestOptions::default()
        })
    }
}

#[pymethods]
impl NativeSessionAdapter {
    /// Serve `provider` to the engine. `origin` names the provider and
    /// model its replies come from; `max_output_tokens` bounds each reply
    /// unless the host sets a limit itself.
    #[new]
    #[pyo3(signature = (provider, *, family = None, id_factory = None, origin = None,
        max_output_tokens = 32_768, request_parameters = None))]
    fn new(
        provider: &Bound<'_, PyAny>,
        family: Option<&Bound<'_, PyAny>>,
        id_factory: Option<&Bound<'_, PyAny>>,
        origin: Option<(String, String)>,
        max_output_tokens: u32,
        request_parameters: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let _ = id_factory;
        if max_output_tokens == 0 {
            return Err(invalid_input("max_output_tokens must be positive"));
        }
        let py = provider.py();
        let family = match family {
            Some(family) => family.clone(),
            None => native(py)?.getattr("NativeToolsAdapter")?.call0()?,
        };
        let (engine, wire): (Arc<dyn Transport>, Option<Arc<dyn Wire>>) = if let Ok(openrouter) =
            provider.cast::<provider_openrouter::OpenRouterProvider>()
        {
            let (engine, wire) = provider_openrouter::engine(openrouter)?;
            (engine, Some(wire))
        } else if let Ok(chatgpt) = provider.cast::<provider_chatgpt::ChatGptSubscriptionProvider>()
        {
            let (engine, wire) = provider_chatgpt::engine(chatgpt);
            (engine, Some(wire))
        } else {
            if !provider.hasattr("stream")? {
                return Err(PyValueError::new_err(
                    "a provider streams: it needs stream(messages=..., tools=...)",
                ));
            }
            let python: Arc<dyn Transport> = Arc::new(PythonProvider {
                origin: origin.clone(),
                provider: provider.clone().unbind(),
                connection: format!("{}:python", crate::binding().replay_scope),
            });
            (python, None)
        };
        Ok(Self {
            provider: engine,
            wrapped: provider.clone().unbind(),
            family: family.unbind(),
            origin,
            max_output_tokens,
            parameters: Mutex::new(Some(copy_payload(py, request_parameters)?.unbind())),
            wire,
        })
    }

    /// The provider this adapter serves.
    #[getter]
    fn provider(&self, py: Python<'_>) -> Py<PyAny> {
        self.wrapped.clone_ref(py)
    }

    #[getter]
    fn origin(&self) -> Option<(String, String)> {
        self.origin.clone()
    }

    #[getter]
    fn max_output_tokens(&self) -> u32 {
        self.max_output_tokens
    }

    /// The account or key the provider's replay evidence is bound to.
    #[getter]
    fn connection(&self) -> String {
        self.provider.connection().to_owned()
    }

    #[getter]
    fn request_parameters<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let parameters = lock(&self.parameters);
        copy_payload(
            py,
            parameters
                .as_ref()
                .map(|parameters| parameters.bind(py).as_any()),
        )
    }

    /// The request this adapter sends for `messages` outside any
    /// conversation, as the host audits it: the projected provider messages and
    /// options, and for Syzygy's providers the exact body they send.
    #[pyo3(signature = (*, messages, role = "primary", tools = None, response_format = None, options = None))]
    fn request_snapshot<'py>(
        &self,
        py: Python<'py>,
        messages: &Bound<'py, PyAny>,
        role: &str,
        tools: Option<&Bound<'py, PyAny>>,
        response_format: Option<&Bound<'py, PyAny>>,
        options: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let prepared = self.prepare(messages, options)?;
        let request = self.request_options(tools, response_format, options)?;
        let snapshot = self.request_parameters(py)?;
        snapshot.set_item("projection", "native-session-v7")?;
        let payload = PyList::empty(py);
        for message in prepared.try_iter()? {
            payload.append(message?.call_method0("as_wire")?)?;
        }
        snapshot.set_item("messages", payload)?;
        snapshot.set_item("role", role)?;
        snapshot.set_item("tools", tools)?;
        snapshot.set_item("response_format", response_format)?;
        let streaming = self.wrapped.bind(py).getattr("streaming");
        snapshot.set_item(
            "stream",
            streaming.map_or(Ok(true), |streaming| streaming.is_truthy())?,
        )?;
        snapshot.set_item("max_tokens", request.max_output_tokens)?;
        if request.tool_choice == runtime::contracts::model::ToolChoice::None {
            snapshot.set_item("tool_choice", "none")?;
        }
        let history = crate::provider_syzygy::history(&prepared)?;
        // A Syzygy provider shows the exact body, or why it cannot build one;
        // another provider's audit adds what it records without replacing
        // what the snapshot already names, such as the tools it was given.
        let (audit, replaces) = match &self.wire {
            Some(wire) => (
                Some(
                    wire.body(&history, &request)
                        .map_err(|error| PyValueError::new_err(error.message))?,
                ),
                true,
            ),
            None => (self.provider.audit(&history, &request), false),
        };
        if let Some(Value::Object(audit)) = audit {
            for (key, value) in audit {
                if replaces || !snapshot.contains(&key)? {
                    snapshot.set_item(key, to_python(py, &value)?)?;
                }
            }
        }
        Ok(snapshot)
    }

    /// One reply to `messages`, outside any conversation, projected as a
    /// turn projects them. Returns the reply as an outgoing session message.
    #[pyo3(signature = (*, messages, role = "primary", tools = None, response_format = None))]
    fn complete<'py>(
        &self,
        py: Python<'py>,
        messages: &Bound<'py, PyAny>,
        role: &str,
        tools: Option<&Bound<'py, PyAny>>,
        response_format: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, SessionMessage>> {
        let _ = role;
        let history = crate::provider_syzygy::history(&self.prepare(messages, None)?)?;
        let options = self.request_options(tools, response_format, None)?;
        let provider = Arc::clone(&self.provider);
        let reply = py.detach(move || -> Result<ModelReply, ProviderError> {
            for frame in checked_stream(&history, provider.request(&history, &options)?) {
                if let Frame::Completed(reply) = frame? {
                    return Ok(reply);
                }
            }
            Err(ProviderError::transient(
                "the provider stream ended before its reply completed",
            ))
        });
        let reply = reply.map_err(|error| raise_provider_error(py, &error))?;
        let requests = reply
            .calls
            .iter()
            .map(|call| {
                let arguments = match &call.input {
                    ToolInput::Function { arguments } => arguments,
                    ToolInput::Custom { input } => input,
                };
                runtime::contracts::session::ToolRequest::new(
                    call.call_id.as_str(),
                    call.name.as_str(),
                    arguments.as_str(),
                )
                .map(ToolRequest)
                .map_err(invalid_input)
            })
            .collect::<PyResult<Vec<_>>>()?;
        let keywords = PyDict::new(py);
        if let Some(usage) = reply.usage {
            keywords.set_item("result", to_python(py, &json!({"usage": usage}))?)?;
        }
        keywords.set_item("requests", PyTuple::new(py, requests)?)?;
        let content = py
            .get_type::<MessageContent>()
            .call((&reply.text, "agent"), Some(&keywords))?;
        let id = if reply.id.is_empty() {
            "completion".to_owned()
        } else {
            reply.id.clone()
        };
        Ok(py
            .get_type::<SessionMessage>()
            .call1((id, "outgoing", content))?
            .cast_into::<SessionMessage>()?)
    }
}

/// A provider failure as the host's exception.
pub(crate) fn raise_provider_error(py: Python<'_>, error: &ProviderError) -> PyErr {
    let raise = || -> PyResult<PyErr> {
        let errors = crate::errors(py)?;
        if error.disconnected {
            return Ok(PyErr::from_value(
                errors
                    .getattr("ProviderUnreachableError")?
                    .call1((error.message.clone(),))?,
            ));
        }
        let fields = PyDict::new(py);
        if let Some(status) = error.status {
            fields.set_item("status", status)?;
        }
        fields.set_item("transient", error.is_transient())?;
        if let Some(delay) = error.retry_after() {
            fields.set_item("retry_after", delay.as_secs_f64())?;
        }
        Ok(PyErr::from_value(
            errors
                .getattr("ProviderRejectedError")?
                .call((error.message.clone(),), Some(&fields))?,
        ))
    };
    crate::account_failure(py, raise().unwrap_or_else(|error| error), error)
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<NativeSessionAdapter>()
}
