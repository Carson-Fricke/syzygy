//! Model providers for the engine. `NativeSessionAdapter` serves a
//! conversation's model: Syzygy's OpenRouter and ChatGPT providers as they
//! are, or a provider written in Python (see [`provider_python`]).
//!
//! [`provider_python`]: crate::provider_python

use std::sync::{Arc, Mutex, PoisonError};

use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyDict, PyList, PyTuple},
};
use runtime::contracts::model::{
    Frame, ModelItem, ModelReply, ProviderError, RequestOptions, ToolInput, Transport,
    checked_stream,
};
use serde_json::{Value, json};

use crate::{
    copy_payload, invalid_input,
    json_codec::to_python,
    messages::{MessageContent, SessionMessage, ToolRequest},
    native, provider_chatgpt, provider_openrouter,
    provider_python::PythonProvider,
    provider_syzygy::output_format,
};

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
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
            let python = PythonProvider::new(origin.clone(), provider.clone().unbind());
            (Arc::new(python), None)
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
