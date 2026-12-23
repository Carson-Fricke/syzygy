//! the host's OpenRouter profiles, served by Syzygy's OpenRouter adapter.

use std::{sync::Arc, time::Duration};

use pyo3::{
    PyTraverseError, PyVisit,
    exceptions::{PyException, PyRuntimeError},
    prelude::*,
    types::{PyDict, PyList, PyTuple},
};
use runtime::{
    contracts::model::{
        ErrorKind, ModelItem, ModelReply, ProviderError, RequestOptions, Support, ToolInput,
        Transport,
    },
    openrouter::{ChatCompletions, Settings, ToolNames, request_body},
};
use serde_json::{Value, json};

use crate::{
    invalid_input, native,
    provider_adapter::Wire,
    provider_capability::{OPENROUTER, Status},
    provider_http::{CloseResource, provider_failure},
    provider_syzygy::{
        Finish, ModelStream, Prepare, REPLAY, Request, history, output_format, tool_catalog,
        tool_choice,
    },
};

/// A standalone projection can include prior turns from a different account.
fn scoped(mut history: Vec<ModelItem>, account: &str, model: &str) -> Vec<ModelItem> {
    for item in &mut history {
        if let ModelItem::Assistant { reply, .. } = item
            && !reply.replay.is_null()
            && (reply.replay["connection"] != account
                || reply.replay["model"] != model
                || reply.replay["provider"] != "openrouter")
        {
            reply.replay = Value::Null;
            reply.id.clear();
            for call in &mut reply.calls {
                call.namespace = None
            }
        }
    }
    history
}
struct Routing {
    key_source: Py<PyAny>,
    profile: Py<PyAny>,
    /// How long to wait for a connection, and then for each part of a response.
    timeout: Duration,
}

impl Routing {
    fn request_parameters<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let profile = self.profile.bind(py);
        let parameters = PyDict::new(py);
        let routing = PyDict::new(py);
        let effort = profile.getattr("reasoning_effort")?;
        let upstream = profile.getattr("upstream_provider")?;
        if !effort.is_none() {
            let reasoning = PyDict::new(py);
            reasoning.set_item("effort", effort)?;
            parameters.set_item("reasoning", reasoning)?;
        }
        if !upstream.is_none() {
            routing.set_item("only", PyList::new(py, [upstream])?)?;
            routing.set_item("allow_fallbacks", false)?;
        }
        if !parameters.is_empty() || !routing.is_empty() {
            routing.set_item("require_parameters", true)?;
            parameters.set_item("provider", routing)?;
        }
        Ok(parameters)
    }

    /// The profile's model and the settings its requests go with.
    fn settings(&self, py: Python<'_>) -> PyResult<(String, Settings)> {
        let profile = self.profile.bind(py);
        let settings = Settings {
            dialect: runtime::openrouter::Dialect::OpenRouter,
            base_url: profile.getattr("base_url")?.extract()?,
            referer: Some(profile.getattr("app_referer")?.extract()?),
            title: Some(profile.getattr("app_title")?.extract()?),
            upstream: profile.getattr("upstream_provider")?.extract()?,
            tool_names: ToolNames::Flat,
            connection: None,

            connect_timeout: self.timeout,
            timeout: self.timeout,
        };
        Ok((profile.getattr("model")?.extract()?, settings))
    }

    /// The profile's model, its settings, and the request for these messages.
    fn request(
        &self,
        py: Python<'_>,
        messages: &Bound<'_, PyAny>,
        tools: Option<&Bound<'_, PyAny>>,
        response_format: Option<&Bound<'_, PyAny>>,
        options: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<(String, Settings, Vec<ModelItem>, RequestOptions)> {
        let profile = self.profile.bind(py);
        // Completion options carry their own output limit; otherwise the profile's applies.
        let options = match options {
            Some(options) if options.is_truthy()? => Some(options),
            _ => None,
        };
        let limit = match options {
            Some(options) => options.getattr("max_output_tokens")?,
            None => profile.getattr("max_output_tokens")?,
        };
        let request = RequestOptions {
            context_management: false,
            summarizing: false,
            provider_model: None,
            typed_tools: Default::default(),
            provider_tools: vec![],
            cancellation: None,
            instructions: None,
            tools: tool_catalog(tools)?,
            tool_choice: tool_choice(options)?,
            max_output_tokens: limit.extract()?,
            output_format: output_format(response_format)?,
            reasoning_effort: profile.getattr("reasoning_effort")?.extract()?,
            fast: false,
            files: None,
        };
        let (model, settings) = self.settings(py)?;
        Ok((model, settings, history(messages)?, request))
    }
}

/// The API key the source holds now, or the host's rejection when it has none.
fn resolve_key(source: &Bound<'_, PyAny>) -> PyResult<String> {
    let py = source.py();
    let key = match source.call_method0("key") {
        Ok(key) => key,
        Err(error) if error.is_instance_of::<PyException>(py) => {
            return Err(provider_failure(
                py,
                "ProviderRejectedError",
                "openrouter api key is not available",
                None,
                Some(error),
            )?);
        }
        Err(error) => return Err(error),
    };
    if !key.is_truthy()? {
        return Err(provider_failure(
            py,
            "ProviderRejectedError",
            "openrouter api key is empty",
            None,
            None,
        )?);
    }
    key.extract()
}

/// Raise an OpenRouter failure as the host's exception. A lost connection leaves
/// the outcome unknown; anything else is a rejection, with the HTTP status
/// and requested delay when there were any.
fn failure(py: Python<'_>, error: ProviderError) -> PyErr {
    let raise = || -> PyResult<PyErr> {
        if error.disconnected {
            let cause = PyRuntimeError::new_err(error.message.clone());
            return provider_failure(
                py,
                "ProviderUnreachableError",
                "openrouter transport is unreachable",
                None,
                Some(cause),
            );
        }
        let fields = PyDict::new(py);
        if let Some(status) = error.status {
            fields.set_item("status", status)?;
        }
        fields.set_item("transient", error.is_transient())?;
        if let Some(delay) = error.retry_after() {
            fields.set_item("retry_after", delay.as_secs_f64())?;
        }
        provider_failure(
            py,
            "ProviderRejectedError",
            &error.message,
            Some(&fields),
            None,
        )
    };
    crate::account_failure(py, raise().unwrap_or_else(|error| error), &error)
}

/// the host's completion record for a reply. The served model, upstream provider,
/// finish reason and token counts come from its replay evidence.
fn completion<'py>(
    py: Python<'py>,
    reply: ModelReply,
    fallback_model: &str,
    role: &str,
    reasoning: &str,
) -> PyResult<Bound<'py, PyAny>> {
    let module = native(py)?;
    let mut calls = Vec::new();
    for call in &reply.calls {
        let ToolInput::Function { arguments } = &call.input else {
            return Err(invalid_input("unexpected custom tool from OpenRouter"));
        };
        calls.push(
            module
                .getattr("ToolCall")?
                .call1((&call.call_id, &call.name, arguments))?,
        );
    }
    let fields = PyDict::new(py);
    fields.set_item("tool_calls", PyTuple::new(py, calls)?)?;
    fields.set_item("display_reasoning", reasoning)?;
    let continuation = PyDict::new(py);
    continuation.set_item(REPLAY, reply.replay.to_string())?;
    fields.set_item("continuation", continuation)?;
    let message = module
        .getattr("ProviderMessage")?
        .call(("assistant", &reply.text), Some(&fields))?;
    let evidence = &reply.replay;
    let text = |key: &str| evidence[key].as_str().map(str::to_owned);

    let fields = PyDict::new(py);
    fields.set_item("message", message)?;
    fields.set_item(
        "model",
        text("served_model").unwrap_or_else(|| fallback_model.to_owned()),
    )?;
    fields.set_item("provider", OPENROUTER)?;
    fields.set_item("role", role)?;
    fields.set_item(
        "prompt_tokens",
        reply.usage.as_deref().and_then(|usage| usage.input_tokens),
    )?;
    fields.set_item(
        "completion_tokens",
        reply.usage.as_deref().and_then(|usage| usage.output_tokens),
    )?;
    fields.set_item("upstream_provider", text("upstream_provider"))?;
    fields.set_item("generation_id", reply.id)?;
    fields.set_item("finish_reason", text("finish_reason"))?;
    if let Some(usage) = &reply.usage {
        fields.set_item(
            "usage",
            crate::json_codec::to_python(py, &serde_json::json!(usage))?,
        )?;
    }
    module.getattr("ModelCompletion")?.call((), Some(&fields))
}

#[pyclass(module = "syzygy", subclass)]
pub(crate) struct OpenRouterProvider {
    routing: Option<Routing>,
}

impl OpenRouterProvider {
    fn routing(&self) -> PyResult<&Routing> {
        self.routing
            .as_ref()
            .ok_or_else(|| PyRuntimeError::new_err("OpenRouter provider has been cleared"))
    }
}

#[pymethods]
impl OpenRouterProvider {
    #[classattr]
    #[pyo3(name = "streaming")]
    const STREAMING: bool = true;

    #[new]
    #[pyo3(signature = (profile, key_source, *, timeout = 60.0))]
    fn new(profile: Py<PyAny>, key_source: Py<PyAny>, timeout: f64) -> PyResult<Self> {
        let timeout = Duration::try_from_secs_f64(timeout)
            .ok()
            .filter(|timeout| !timeout.is_zero())
            .ok_or_else(|| invalid_input("timeout must be a positive number of seconds"))?;
        Ok(Self {
            routing: Some(Routing {
                key_source,
                profile,
                timeout,
            }),
        })
    }

    #[getter]
    fn provider_name(&self) -> &'static str {
        OPENROUTER
    }

    #[getter]
    fn profile_id<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.routing()?.profile.bind(py).getattr("profile_id")
    }

    #[getter]
    fn model<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.routing()?.profile.bind(py).getattr("model")
    }

    #[getter]
    fn continuation_origin<'py>(&self, py: Python<'py>) -> PyResult<(String, Bound<'py, PyAny>)> {
        let endpoint = self
            .routing()?
            .profile
            .bind(py)
            .getattr("upstream_provider")?;
        let provider = if endpoint.is_none() {
            OPENROUTER.to_owned()
        } else {
            format!("{OPENROUTER}:{endpoint}")
        };
        Ok((provider, self.model(py)?))
    }

    #[getter]
    fn request_parameters<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        self.routing()?.request_parameters(py)
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        let profile = self.routing()?.profile.bind(py);
        Ok(format!(
            "OpenRouterProvider(profile_id={}, base_url={}, model={})",
            profile.getattr("profile_id")?.repr()?,
            profile.getattr("base_url")?.repr()?,
            profile.getattr("model")?.repr()?,
        ))
    }

    #[pyo3(signature = (*, messages, role = "primary", tools = None, response_format = None))]
    fn complete<'py>(
        slf: &Bound<'py, Self>,
        messages: &Bound<'py, PyAny>,
        role: &str,
        tools: Option<&Bound<'py, PyAny>>,
        response_format: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let fields = PyDict::new(py);
        fields.set_item("messages", messages)?;
        fields.set_item("role", role)?;
        fields.set_item("tools", tools)?;
        fields.set_item("response_format", response_format)?;
        let stream = slf.call_method("stream", (), Some(&fields))?;
        let mut close = CloseResource::new(stream.clone());
        let completion = (|| {
            let kind = native(py)?.getattr("ModelCompletion")?;
            for event in stream.try_iter()? {
                let event = event?;
                if event.is_instance(&kind)? {
                    return Ok(event);
                }
            }
            Err(provider_failure(
                py,
                "ProviderRejectedError",
                "provider stream omitted its completion",
                None,
                None,
            )?)
        })();
        close.close(py)?;
        completion
    }

    #[pyo3(signature = (*, messages, role = "primary", tools = None, response_format = None, options = None))]
    fn stream(
        &self,
        py: Python<'_>,
        messages: &Bound<'_, PyAny>,
        role: &str,
        tools: Option<&Bound<'_, PyAny>>,
        response_format: Option<&Bound<'_, PyAny>>,
        options: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<ModelStream> {
        let route = self.routing()?;
        let (model, settings, history, request) =
            route.request(py, messages, tools, response_format, options)?;
        // An invalid request fails here, as it does for the audit, before any I/O.
        request_body(
            &model,
            "unbound",
            &settings,
            &scoped(history.clone(), "unbound", &model),
            &request,
        )
        .map_err(invalid_input)?;
        let source = route.key_source.clone_ref(py);
        let served = model.clone();
        // The key is read again for every request, so a rotated key applies at once.
        let prepare: Prepare = Box::new(move |py| {
            let key = resolve_key(source.bind(py))?;
            let history = scoped(history, &runtime::openrouter::connection(&key), &served);
            let request: Request = Box::new(move || {
                ChatCompletions::new(&key, &served, settings)?.request(&history, &request)
            });
            Ok(request)
        });
        let role = role.to_owned();
        let finish: Finish =
            Box::new(move |py, reply, reasoning| completion(py, reply, &model, &role, reasoning));
        Ok(ModelStream::new(prepare, finish, failure))
    }

    fn preflight<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let route = self.routing()?;
        let profile = route.profile.bind(py);
        let id = profile.getattr("profile_id")?;
        let model = profile.getattr("model")?;
        let snapshot = |reason, available, authenticated| {
            Status {
                provider: OPENROUTER,
                profile_id: Some(&id),
                available,
                authenticated,
                reason,
            }
            .snapshot(
                py,
                Some(&model),
                available,
                if available {
                    "ready"
                } else {
                    "provider_unavailable"
                },
            )
        };
        if !profile.getattr("enabled")?.is_truthy()? {
            return snapshot("not_configured", false, false);
        }
        let key = match resolve_key(route.key_source.bind(py)) {
            Ok(key) => key,
            Err(error) if error.is_instance_of::<PyException>(py) => {
                return snapshot("authentication_unavailable", false, false);
            }
            Err(error) => return Err(error),
        };
        // A one-token request, dropped as soon as OpenRouter accepts it.
        let ping = PyList::new(
            py,
            [native(py)?
                .getattr("ProviderMessage")?
                .call1(("user", "ping"))?],
        )?;
        let (model, settings, history, mut request) =
            route.request(py, ping.as_any(), None, None, None)?;
        request.max_output_tokens = Some(1);
        let probe = py.detach(|| {
            ChatCompletions::new(&key, &model, settings)?
                .request(&history, &request)
                .map(drop)
        });
        match probe {
            Ok(()) => snapshot("ready", true, true),
            Err(error)
                if error.kind == ErrorKind::Auth || matches!(error.status, Some(401 | 403)) =>
            {
                snapshot("authentication_unavailable", false, true)
            }
            Err(_) => snapshot("provider_unreachable", false, true),
        }
    }

    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        if let Some(route) = &self.routing {
            visit.call(&route.profile)?;
            visit.call(&route.key_source)?;
        }
        Ok(())
    }

    fn __clear__(&mut self) {
        self.routing = None;
    }
}

/// An OpenRouter profile serving the engine. The key and the profile are
/// read again for every request, so a rotated key applies at once.
struct Engine {
    provider: Py<OpenRouterProvider>,
    account: String,
    model: String,
}

use runtime::contracts::model::{Account, Body, Codec, EventStream, Prepared, ProviderModel};

impl Codec for &Engine {
    fn render(&self, request: &Prepared<'_>, model: &ProviderModel) -> Result<Body, ProviderError> {
        let (id, settings, options) = Python::attach(|py| self.prepared(py, request.options))
            .map_err(|e| ProviderError::invalid(e.to_string()))?;
        if id != model.id {
            return Err(ProviderError::invalid("model changed before rendering"));
        }
        runtime::openrouter::Completions(&settings).render(
            &Prepared {
                options: &options,
                ..*request
            },
            model,
        )
    }
}

impl Transport for Engine {
    fn codec(&self, _: &Prepared<'_>) -> Result<Box<dyn Codec + '_>, ProviderError> {
        Ok(Box::new(self))
    }

    fn connection(&self) -> &str {
        &self.account
    }
    fn wire(&self) -> runtime::contracts::model::WireKind {
        use runtime::contracts::model::WireKind;
        WireKind::ChatCompletions(runtime::contracts::model::Dialect::OpenRouter)
    }
    fn model_id(&self) -> Option<&str> {
        Some(&self.model)
    }

    fn support(&self) -> Support {
        runtime::openrouter::SUPPORT
    }

    fn send(&self, body: Body, account: &Account) -> Result<EventStream, ProviderError> {
        let (key, model, settings) = Python::attach(|py| {
            let load = || -> PyResult<_> {
                let provider = self.provider.bind(py).borrow();
                let route = provider.routing()?;
                let key = resolve_key(route.key_source.bind(py))?;
                let (model, settings) = route.settings(py)?;
                Ok((key, model, settings))
            };
            load().map_err(|e| crate::provider_python::provider_error(py, e))
        })?;
        if runtime::openrouter::connection(&key) != self.account || model != self.model {
            return Err(ProviderError::auth(
                "OpenRouter account or model changed after request admission",
            ));
        }
        ChatCompletions::new(&key, &model, settings)?.send(body, account)
    }

    /// The exact body the request sends, as the host audits it.
    fn audit(&self, history: &[ModelItem], options: &RequestOptions) -> Option<Value> {
        Wire::body(self, history, options).ok()
    }
}

impl Wire for Engine {
    fn body(
        &self,
        history: &[ModelItem],
        options: &RequestOptions,
    ) -> Result<Value, ProviderError> {
        let (model, settings, options) = Python::attach(|py| self.prepared(py, options))
            .map_err(|error| ProviderError::invalid(error.to_string()))?;
        let body = request_body(
            &model,
            &self.account,
            &settings,
            &scoped(history.to_vec(), &self.account, &model),
            &options,
        )?;
        Ok(json!({"projection": "syzygy-openrouter-v1", "wire_body": body}))
    }
}

impl Engine {
    /// The model, settings and options a request goes out with: the
    /// profile's output limit and reasoning effort unless the request sets
    /// its own.
    fn prepared(
        &self,
        py: Python<'_>,
        options: &RequestOptions,
    ) -> PyResult<(String, Settings, RequestOptions)> {
        let provider = self.provider.bind(py).borrow();
        let route = provider.routing()?;
        let (model, settings) = route.settings(py)?;
        let profile = route.profile.bind(py);
        let mut options = options.clone();
        if options.max_output_tokens.is_none() {
            options.max_output_tokens = profile.getattr("max_output_tokens")?.extract()?;
        }
        if options.reasoning_effort.is_none() {
            options.reasoning_effort = profile.getattr("reasoning_effort")?.extract()?;
        }
        Ok((model, settings, options))
    }
}

/// The engine's provider for an OpenRouter profile.
/// The engine provider for an OpenRouter provider, and its request bodies.
pub(crate) fn engine(
    provider: &Bound<'_, OpenRouterProvider>,
) -> PyResult<(Arc<dyn Transport>, Arc<dyn Wire>)> {
    let py = provider.py();
    let bound = provider.borrow();
    let settings = bound.routing()?;
    let model = settings.profile.bind(py).getattr("model")?.extract()?;
    // A keyless adapter can prepare offline snapshots, but cannot send a request.
    let account = resolve_key(settings.key_source.bind(py))
        .map(|key| runtime::openrouter::connection(&key))
        .or_else(|error| {
            if error.is_instance_of::<PyException>(py) {
                Ok("unbound".to_owned())
            } else {
                Err(error)
            }
        })?;
    let engine = Arc::new(Engine {
        model,
        account,
        provider: provider.clone().unbind(),
    });
    Ok((Arc::clone(&engine) as Arc<dyn Transport>, engine))
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<OpenRouterProvider>()
}
