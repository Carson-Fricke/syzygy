//! Turn a scoped neutral transcript into one provider-visible message sequence.

use std::collections::HashSet;

use pyo3::{
    exceptions::{PyTypeError, PyValueError},
    prelude::*,
    types::{PyBool, PyDict, PyList, PyModule, PyString, PyTuple},
};
use runtime::contracts::MessageDirection;
use runtime::projection::{Continuation, IncompleteReason, Item, Message, Request, project};

use crate::invalid_input;
use crate::messages::{MessageContent, SessionMessage};

type Origin = Option<(String, String)>;

fn field<'py>(mapping: &Bound<'py, PyAny>, key: &str) -> PyResult<Bound<'py, PyAny>> {
    mapping.call_method1("get", (key,))
}

fn interrupted(result: &Bound<'_, PyAny>) -> PyResult<bool> {
    Ok(field(result, "interrupted")?
        .cast::<PyBool>()
        .is_ok_and(|value| value.is_true()))
}

fn continuation<'py>(
    message: &SessionMessage,
    result: &Bound<'py, PyAny>,
    origin: &Origin,
) -> PyResult<(Option<Bound<'py, PyAny>>, bool)> {
    if message.value.direction() != MessageDirection::Outgoing || interrupted(result)? {
        return Ok((None, false));
    }
    let value = field(result, "provider_continuation")?;
    if value.is_none() {
        if !result.contains("provider_continuation")?
            && field(result, "provider_metadata")?.is_truthy()?
        {
            return Err(invalid_input(
                "outdated model message has no captured provider continuation",
            ));
        }
        return Ok((None, false));
    }
    let invalid = || invalid_input("invalid provider continuation in canonical message");
    if !crate::messages::is_mapping(&value)? {
        return Err(invalid());
    }
    let fields = field(&value, "fields")?;
    if !crate::messages::is_mapping(&fields)? {
        return Err(invalid());
    }
    let origin_field = |name| {
        let value = field(&value, name)?;
        if !value.is_instance_of::<PyString>() || !value.is_truthy()? {
            return Err(invalid_input("provider continuation has no origin"));
        }
        Ok(value)
    };
    let provider = origin_field("provider")?;
    let model = origin_field("model")?;
    if let Some((expected_provider, expected_model)) = origin
        && (!provider.eq(expected_provider)? || !model.eq(expected_model)?)
    {
        return Ok((None, true));
    }
    Ok((Some(fields), false))
}

/// Whether the provider this transcript goes to, named by its origin, is
/// served by Syzygy.
fn sealed_replay_required(origin: &Origin) -> bool {
    origin.as_ref().is_some_and(|(provider, _)| {
        provider.starts_with("chatgpt:")
            || provider == crate::provider_capability::OPENROUTER
            || provider.starts_with("openrouter:")
    })
}

/// Whether continuation fields carry sealed Syzygy replay evidence.
fn sealed(fields: Option<&Bound<'_, PyAny>>) -> PyResult<bool> {
    match fields {
        Some(fields) => fields.contains(crate::provider_syzygy::REPLAY),
        None => Ok(false),
    }
}

fn result<'py>(content: &MessageContent, py: Python<'py>) -> Bound<'py, PyAny> {
    content
        .result
        .as_ref()
        .map(|value| value.bind(py).clone())
        .unwrap_or_else(|| PyDict::new(py).into_any())
}

fn canonical_json<'py>(
    encoder: &Bound<'py, PyModule>,
    value: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let keywords = PyDict::new(encoder.py());
    keywords.set_item("ensure_ascii", true)?;
    keywords.set_item("sort_keys", true)?;
    keywords.set_item("separators", (",", ":"))?;
    encoder.getattr("dumps")?.call((value,), Some(&keywords))
}

fn planned_message(
    value: &Bound<'_, SessionMessage>,
    origin: &Origin,
    sealed_replay: bool,
) -> PyResult<Message> {
    let py = value.py();
    let message = value.get();
    let content = message.content.bind(py).get();
    let correlation = content.value.correlation().cloned();
    let requests = content
        .value
        .requests()
        .iter()
        .map(|request| Request {
            id: request.id().to_owned(),
            name: request.name().to_owned(),
        })
        .collect::<Vec<_>>();
    let status = if requests.is_empty() {
        Continuation::Local
    } else {
        let data = result(content, py);
        match continuation(message, &data, origin) {
            Ok((_, true)) => Continuation::Foreign,
            Ok((None, false)) if interrupted(&data)? => Continuation::Foreign,
            // Syzygy's providers replay a tool call only with the sealed replay
            // evidence they recorded for it. Older replies without it become evidence.
            Ok((fields, false))
                if (sealed_replay || sealed_replay_required(origin))
                    && !sealed(fields.as_ref())? =>
            {
                Continuation::Foreign
            }
            Ok((_, false)) => Continuation::Local,
            Err(error) if error.is_instance_of::<PyValueError>(py) => {
                Continuation::Invalid(error.value(py).str()?.to_str()?.to_owned())
            }
            Err(error) => return Err(error),
        }
    };
    Ok(Message {
        message_id: message.value.message_id().to_owned(),
        requests,
        correlation,
        continuation: status,
    })
}

struct Projection<'py> {
    json: Bound<'py, PyModule>,
    provider_message: Bound<'py, PyAny>,
    tool_call: Bound<'py, PyAny>,
}

// Native replay belongs in the protocol attachment. It is never user-visible transcript text.
fn strip_native_replay(content: &Bound<'_, PyDict>) -> PyResult<()> {
    if let Some(data) = content.get_item("result")?
        && let Ok(data) = data.cast::<PyDict>()
        && let Some(continuation) = data.get_item("provider_continuation")?
        && let Ok(continuation) = continuation.cast::<PyDict>()
        && let Some(fields) = continuation.get_item("fields")?
        && let Ok(fields) = fields.cast::<PyDict>()
        && fields.contains(crate::provider_syzygy::REPLAY)?
    {
        data.del_item("provider_continuation")?;
        if data.is_empty() {
            content.set_item("result", content.py().None())?;
        }
    }
    Ok(())
}

impl<'py> Projection<'py> {
    fn new(py: Python<'py>) -> PyResult<Self> {
        let provider = crate::native(py)?;
        Ok(Self {
            json: py.import("json")?,
            provider_message: provider.getattr("ProviderMessage")?,
            tool_call: provider.getattr("ToolCall")?,
        })
    }

    fn transcript(&self, scope: &[Bound<'py, SessionMessage>]) -> PyResult<Bound<'py, PyTuple>> {
        let py = self.json.py();
        let mut messages = Vec::new();
        let mut entries = Vec::new();
        for message in scope {
            let message = message.get();
            if message.value.direction() == MessageDirection::Instruction {
                messages.push(
                    self.provider_message
                        .call1(("system", message.value.content().text()))?,
                );
            } else {
                let entry = message.as_dict(py)?;
                strip_native_replay(
                    &entry
                        .get_item("content")?
                        .expect("canonical content")
                        .cast_into::<PyDict>()?,
                )?;
                entries.push(entry);
            }
        }
        let transcript = PyDict::new(py);
        transcript.set_item("transcript", PyList::new(py, entries)?)?;
        let content = canonical_json(&self.json, transcript.as_any())?;
        messages.push(self.provider_message.call1(("user", content))?);
        PyTuple::new(py, messages)
    }

    fn ordinary(&self, message: &SessionMessage, origin: &Origin) -> PyResult<Bound<'py, PyAny>> {
        let py = self.json.py();
        let content = message.content.bind(py).get();
        let text = PyString::new(py, content.value.text());
        let data = result(content, py);
        let output = if message.value.direction() == MessageDirection::Incoming
            || !text.call_method0("strip")?.is_truthy()?
        {
            let fields = content.as_dict(py)?;
            fields.del_item("requests")?;
            strip_native_replay(&fields)?;
            canonical_json(&self.json, fields.as_any())?
        } else if message.value.direction() == MessageDirection::Outgoing && interrupted(&data)? {
            let headline = if field(&data, "failure")?.is_none() {
                "Model output interrupted by operator steering.\n"
            } else {
                "Model output interrupted by provider failure; partial evidence only.\n"
            };
            let reasoning = field(&data, "reasoning")?;
            let reasoning = if reasoning.is_truthy()? {
                reasoning.str()?
            } else {
                PyString::new(py, "")
            };
            // Join as Python text to keep escaped surrogate input unchanged.
            PyString::new(py, "").call_method1(
                "join",
                ((
                    headline,
                    "Reasoning so far:\n",
                    reasoning,
                    "\nPartial answer:\n",
                    text,
                ),),
            )?
        } else {
            text.clone().into_any()
        };
        let role = match message.value.direction() {
            MessageDirection::Incoming => "user",
            MessageDirection::Outgoing => "assistant",
            MessageDirection::Instruction => "system",
        };
        let arguments = PyDict::new(py);
        arguments.set_item("continuation", continuation(message, &data, origin)?.0)?;
        self.provider_message.call((role, output), Some(&arguments))
    }

    fn incomplete(
        &self,
        message: &SessionMessage,
        reason: IncompleteReason,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = self.json.py();
        let value = message.as_dict(py)?;
        let content = value
            .get_item("content")?
            .expect("canonical content")
            .cast_into::<PyDict>()?;
        let data = content.get_item("result")?.expect("canonical result");
        if let Ok(data) = data.cast::<PyDict>() {
            data.call_method1("pop", ("provider_continuation", py.None()))?;
            if data.is_empty() {
                content.set_item("result", py.None())?;
            }
        }
        let label = match reason {
            IncompleteReason::ReusedIds => {
                "Incomplete request group (duplicate/reused request IDs) / runtime evidence:\n"
            }
            IncompleteReason::MissingResults => {
                "Incomplete request group (missing results) / runtime evidence:\n"
            }
            IncompleteReason::ForeignOrigin => "Prior-model request / runtime evidence:\n",
        };
        let value = canonical_json(&self.json, value.as_any())?;
        let output = PyString::new(py, label).call_method1("__add__", (value,))?;
        self.provider_message.call1(("user", output))
    }

    fn tool_evidence(
        &self,
        content: &MessageContent,
        arguments: &Bound<'py, PyString>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let py = arguments.py();
        let value = content.as_dict(py)?;
        value.del_item("requests")?;
        strip_native_replay(&value)?;
        let arguments = match self.json.call_method1("loads", (arguments,)) {
            Err(error)
                if error.is_instance_of::<PyValueError>(py)
                    || error.is_instance_of::<PyTypeError>(py) =>
            {
                return Ok(value);
            }
            result => result?,
        };
        let data = value.get_item("result")?.expect("canonical result");
        if arguments.is_instance_of::<PyDict>()
            && let Ok(data) = data.cast::<PyDict>()
            && let Some(repeated) = data.get_item("arguments")?
            && repeated.eq(arguments)?
        {
            data.del_item("arguments")?;
        }
        Ok(value)
    }

    fn group(
        &self,
        projected: &mut Vec<Bound<'py, PyAny>>,
        scope: &[Bound<'py, SessionMessage>],
        message: &SessionMessage,
        results: Vec<Vec<usize>>,
        origin: &Origin,
    ) -> PyResult<()> {
        let py = self.json.py();
        let content = message.content.bind(py).get();
        let requests = content.requests.bind(py);
        let tool_calls = requests
            .iter()
            .map(|request| {
                let request = &request.cast::<crate::messages::ToolRequest>()?.get().0;
                self.tool_call
                    .call1((request.id(), request.name(), request.arguments()))
            })
            .collect::<PyResult<Vec<_>>>()?;
        let arguments = PyDict::new(py);
        arguments.set_item("tool_calls", PyTuple::new(py, tool_calls)?)?;
        arguments.set_item(
            "continuation",
            continuation(message, &result(content, py), origin)?.0,
        )?;
        projected.push(
            self.provider_message
                .call(("assistant", content.value.text()), Some(&arguments))?,
        );
        for (request, results) in requests.iter().zip(results) {
            let request = &request.cast::<crate::messages::ToolRequest>()?.get().0;
            let arguments = PyString::new(py, request.arguments());
            let datums = results
                .into_iter()
                .map(|index| {
                    let output = scope[index].get().content.bind(py).get();
                    self.tool_evidence(output, &arguments)
                })
                .collect::<PyResult<Vec<_>>>()?;
            let evidence = if datums.len() == 1 {
                datums.into_iter().next().expect("one tool result")
            } else {
                let group = PyDict::new(py);
                group.set_item("datums", PyList::new(py, datums)?)?;
                group
            };
            let output = canonical_json(&self.json, evidence.as_any())?;
            let options = PyDict::new(py);
            options.set_item("tool_call_id", request.id())?;
            projected.push(
                self.provider_message
                    .call(("tool", output), Some(&options))?,
            );
        }
        Ok(())
    }
}

/// Project the same immutable session inputs for live execution and replay.
/// With `sealed_replay`, the provider replays a tool call only with the sealed
/// replay evidence it recorded, so other tool exchanges become evidence.
#[pyfunction]
#[pyo3(signature = (messages, *, origin = None, input_mode = "conversation", sealed_replay = false))]
pub fn project_native_messages<'py>(
    messages: &Bound<'py, PyAny>,
    origin: Origin,
    input_mode: &str,
    sealed_replay: bool,
) -> PyResult<Bound<'py, PyTuple>> {
    let py = messages.py();
    let scope = messages
        .try_iter()?
        .map(|message| Ok(message?.cast_into::<SessionMessage>()?))
        .collect::<PyResult<Vec<_>>>()?;
    let projection = Projection::new(py)?;
    if input_mode != "conversation" {
        let mut identities = HashSet::with_capacity(scope.len());
        for message in &scope {
            let identity = message.get().value.message_id().to_owned();
            if !identities.insert(identity) {
                return Err(invalid_input(
                    "session message IDs must be unique within projection scope",
                ));
            }
        }
        return match input_mode {
            "transcript" => projection.transcript(&scope),
            _ => Err(invalid_input("unknown completion input mode")),
        };
    }
    let shape = scope
        .iter()
        .map(|value| planned_message(value, &origin, sealed_replay))
        .collect::<PyResult<Vec<_>>>()?;
    let plan = project(&shape).map_err(invalid_input)?;
    let mut projected = Vec::new();
    for item in plan {
        match item {
            Item::Ordinary { index } => {
                projected.push(projection.ordinary(scope[index].get(), &origin)?)
            }
            Item::Incomplete { index, reason } => {
                projected.push(projection.incomplete(scope[index].get(), reason)?)
            }
            Item::Group { index, results } => {
                projection.group(&mut projected, &scope, scope[index].get(), results, &origin)?
            }
        }
    }
    PyTuple::new(py, projected)
}
