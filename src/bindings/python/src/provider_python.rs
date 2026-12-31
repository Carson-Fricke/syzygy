//! A model provider written in Python, as the engine calls it: any object
//! with the host's provider port, such as a test's scripted provider. Its
//! `stream(messages=..., tools=...)` gets the request as the host's provider
//! messages (the instructions as a system message, then the history, each
//! tool group as an assistant message with its calls followed by one tool
//! message per result) and yields output deltas, then one `ModelCompletion`
//! or outgoing `SessionMessage`.

use pyo3::{
    prelude::*,
    types::{PyDict, PyList, PyTuple},
};
use runtime::contracts::{
    MessageDirection,
    model::{
        Frame, FrameStream, ModelItem, ModelReply, Part, ProviderError, ProviderOutcome,
        RequestOptions, Support, TokenUsage, Tool, ToolCall, ToolInput, Transport,
    },
    session::blank,
};
use serde_json::{Value, json};

use crate::{
    contracts::PyOutputDelta,
    invalid_input,
    json_codec::{to_python, to_value},
    messages::SessionMessage,
    native,
    provider_syzygy::{REPLAY, namespace},
};

/// Every option a Python provider can be asked for.
const PYTHON_SUPPORT: Support = {
    let mut support = Support::basic();

    support.freeform_tools = false;
    support.tool_choice = true;
    support.max_output_tokens = true;
    support.json_output = true;
    support.json_object = true;
    support
};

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
            ModelItem::User(parts) | ModelItem::Agent { parts, .. } => {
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

fn hosted_outcome(reason: Option<&str>) -> ProviderOutcome {
    match reason {
        None => ProviderOutcome::Completed,
        Some(reason) => runtime::openrouter::finish_outcome(reason)
            .or_else(|| runtime::responses::finish_outcome(reason))
            .or_else(|| runtime::anthropic::finish_outcome(reason))
            .unwrap_or_else(|| session_outcome(Some(reason))),
    }
}

fn session_outcome(reason: Option<&str>) -> ProviderOutcome {
    use runtime::engine::read::failures;
    match reason {
        Some(failures::FILTERED | "filtered") => ProviderOutcome::Filtered,
        Some(failures::TRUNCATED | "truncated") => ProviderOutcome::Truncated,
        _ => ProviderOutcome::Failed,
    }
}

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
                assignment: None,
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
                return Ok(Err(runtime::projection::session_failure(session_outcome(
                    reason,
                ))
                .with_usage(usage)));
            }
        }
        if let Some(error) = runtime::projection::completion_failure(
            ProviderOutcome::Completed,
            blank(content.text()) && calls.is_empty(),
        ) {
            return Ok(Err(error.with_usage(usage)));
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
            assignment: None,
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
    let failure = runtime::projection::completion_failure(
        hosted_outcome(finish.as_deref()),
        blank(&text) && calls.is_empty(),
    );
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
pub(crate) struct PythonProvider {
    provider: Py<PyAny>,
    origin: Option<(String, String)>,
    connection: String,
}

impl PythonProvider {
    /// `origin` names the provider and model its replies come from.
    pub(crate) fn new(origin: Option<(String, String)>, provider: Py<PyAny>) -> Self {
        Self {
            provider,
            origin,
            connection: format!("{}:python", crate::binding().replay_scope),
        }
    }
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

#[test]
fn hosted_replies_use_adapter_reasons_and_preserve_session_aliases() {
    use ProviderOutcome::*;
    for (outcome, reasons) in [
        (
            Completed,
            &[
                "stop",
                "end_turn",
                "tool_calls",
                "tool_use",
                "completed",
                "stop_sequence",
            ][..],
        ),
        (Filtered, &["filtered", "refusal", "content_filter"][..]),
        (
            Truncated,
            &[
                "length",
                "max_tokens",
                "max_output_tokens",
                "truncated",
                "model_context_window_exceeded",
            ][..],
        ),
        (Failed, &["error", "unrecognized"][..]),
    ] {
        for reason in reasons {
            assert_eq!(hosted_outcome(Some(reason)), outcome);
        }
    }
    assert_eq!(hosted_outcome(None), Completed);
    assert_eq!(session_outcome(None), Failed);
    assert_eq!(session_outcome(Some("provider_filtered")), Filtered);
    assert_eq!(session_outcome(Some("provider_truncated")), Truncated);
}
