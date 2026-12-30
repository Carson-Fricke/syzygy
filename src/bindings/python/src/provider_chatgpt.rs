//! Adapt the host's projected session messages to the Syzygy Responses provider.

use crate::{
    invalid_input,
    provider_adapter::Wire,
    provider_syzygy::{
        Finish, ModelStream, Prepare, REPLAY, Request, history, namespace, output_format,
        tool_catalog, tool_choice,
    },
};
use std::sync::Arc;

use pyo3::{
    prelude::*,
    types::{PyDict, PyTuple},
};
use runtime::{
    contracts::model::{ModelItem, ModelReply, ProviderError, Support, ToolInput, Transport},
    responses::{AccountStore, ChatGpt, RequestOptions, ResponsesProvider, Settings, request_body},
};
use serde_json::{Value, json};

/// Raise a classified provider failure, keeping any delay the provider asked for.
fn failure(py: Python<'_>, error: ProviderError) -> PyErr {
    let status = error.status.map(|status| status.to_string());
    let raised = crate::providers::provider_error(
        py,
        error.message.clone(),
        status.as_deref(),
        error.is_transient(),
    )
    .unwrap_or_else(|e| e);
    if let Some(delay) = error.retry_after() {
        let _ = raised.value(py).setattr("retry_after", delay.as_secs_f64());
    }
    crate::account_failure(py, raised, &error)
}

#[pyclass(module = "syzygy", frozen)]
pub(crate) struct ChatGptSubscriptionProvider {
    #[pyo3(get)]
    model: String,
    reasoning_effort: Option<String>,
    account: String,
}

impl ChatGptSubscriptionProvider {
    fn options(
        &self,
        tools: Option<&Bound<'_, PyAny>>,
        response_format: Option<&Bound<'_, PyAny>>,
        options: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<RequestOptions> {
        Ok(RequestOptions {
            tools: tool_catalog(tools)?,
            tool_choice: tool_choice(options)?,
            reasoning_effort: self.reasoning_effort.clone(),
            output_format: output_format(response_format)?,
            ..RequestOptions::default()
        })
    }
}

#[pymethods]
impl ChatGptSubscriptionProvider {
    #[classattr]
    #[pyo3(name = "streaming")]
    const STREAMING: bool = true;

    #[new]
    #[pyo3(signature=(model, reasoning_effort=None, *, account_scope=None))]
    fn new(
        model: String,
        reasoning_effort: Option<String>,
        account_scope: Option<String>,
    ) -> PyResult<Self> {
        if model.trim().is_empty() {
            return Err(invalid_input("select a ChatGPT subscription model"));
        }
        let account = match account_scope {
            Some(scope) if scope.trim().is_empty() => {
                return Err(invalid_input("empty ChatGPT account scope"));
            }
            Some(scope) => scope,
            None => AccountStore::default_location()
                .map_err(invalid_input)?
                .replay_scope()
                .map_err(invalid_input)?,
        };
        Ok(Self {
            model,
            reasoning_effort,
            account,
        })
    }
    #[getter]
    fn provider_name(&self) -> &'static str {
        "chatgpt"
    }
    #[getter]
    fn continuation_origin(&self) -> (String, &str) {
        (format!("chatgpt:{}", self.account), &self.model)
    }
    #[getter]
    fn request_parameters<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let params = PyDict::new(py);
        params.set_item("provider", "chatgpt")?;
        params.set_item("model", &self.model)?;
        params.set_item("reasoning_effort", &self.reasoning_effort)?;
        Ok(params)
    }
    #[pyo3(signature=(*,messages,role="primary",tools=None,response_format=None,options=None))]
    fn stream(
        &self,
        messages: &Bound<'_, PyAny>,
        role: &str,
        tools: Option<&Bound<'_, PyAny>>,
        response_format: Option<&Bound<'_, PyAny>>,
        options: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<ModelStream> {
        let history = history(messages)?;
        let options = self.options(tools, response_format, options)?;
        // An invalid request fails here, as it does for the audit, before any I/O.
        request_body(
            &self.model,
            &self.account,
            &history,
            &options,
            &Settings::default(),
        )
        .map_err(invalid_input)?;
        let (model, account) = (self.model.clone(), self.account.clone());
        let prepare: Prepare = Box::new(move |_| {
            let request: Request = Box::new(move || start(&model, &account, &history, &options));
            Ok(request)
        });
        let (model, role) = (self.model.clone(), role.to_owned());
        let finish: Finish =
            Box::new(move |py, reply, reasoning| completion(py, reply, &model, &role, reasoning));
        Ok(ModelStream::new(prepare, finish, failure))
    }
}

/// Sign in as the selected account and send the request.
fn start(
    model: &str,
    account: &str,
    history: &[ModelItem],
    options: &RequestOptions,
) -> Result<runtime::contracts::model::FrameStream, ProviderError> {
    let accounts =
        AccountStore::default_location().map_err(|error| ProviderError::auth(error.to_string()))?;
    let provider = ResponsesProvider::new(ChatGpt::new()?, accounts, model, Settings::default())?;
    if provider.connection() != account {
        return Err(ProviderError::auth("selected ChatGPT account changed"));
    }
    provider.request(history, options)
}

fn completion<'py>(
    py: Python<'py>,
    reply: ModelReply,
    model: &str,
    role: &str,
    reasoning: &str,
) -> PyResult<Bound<'py, PyAny>> {
    let module = crate::native(py)?;
    let mut calls = Vec::new();
    for call in &reply.calls {
        let ToolInput::Function { arguments } = &call.input else {
            return Err(crate::providers::provider_error(
                py,
                "unexpected custom tool from ChatGPT",
                None,
                false,
            )
            .unwrap_or_else(|error| error));
        };
        if call.namespace.as_deref() != Some(namespace()) {
            return Err(crate::providers::provider_error(
                py,
                "unexpected ChatGPT tool namespace",
                None,
                false,
            )
            .unwrap_or_else(|error| error));
        }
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
        .call(("assistant", reply.text), Some(&fields))?;
    let values = PyDict::new(py);
    values.set_item("generation_id", reply.id)?;
    values.set_item(
        "finish_reason",
        if reply.calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        },
    )?;

    if let Some(usage) = &reply.usage {
        values.set_item(
            "usage",
            crate::json_codec::to_python(py, &serde_json::json!(usage))?,
        )?;
    }
    module.getattr("ModelCompletion")?.call(
        (
            message,
            model,
            "chatgpt",
            role,
            reply.usage.as_deref().and_then(|usage| usage.input_tokens),
            reply.usage.as_deref().and_then(|usage| usage.output_tokens),
        ),
        Some(&values),
    )
}

/// A ChatGPT subscription model serving the engine, signed in as the
/// selected account for every request.
struct Engine {
    model: String,
    reasoning_effort: Option<String>,
    account: String,
}

use runtime::contracts::model::{Account, Body, Codec, EventStream, Prepared, ProviderModel};

impl Codec for &Engine {
    fn contract(&self) -> Option<runtime::contracts::model::WireContract> {
        Some(runtime::responses::Protocol::Standard.contract())
    }
    fn render(&self, request: &Prepared<'_>, model: &ProviderModel) -> Result<Body, ProviderError> {
        let options = self.options(request.options);
        runtime::responses::Responses(&Settings::default()).render(
            &Prepared {
                options: &options,
                ..*request
            },
            model,
        )
    }
}

impl Transport for Engine {
    fn codec(&self) -> Box<dyn Codec + '_> {
        Box::new(self)
    }

    fn wire(&self) -> runtime::contracts::model::WireKind {
        use runtime::contracts::model::WireKind;
        WireKind::OpenAiResponses
    }
    fn model_id(&self) -> Option<&str> {
        Some(&self.model)
    }
    fn connection(&self) -> &str {
        &self.account
    }

    fn support(&self) -> Support {
        runtime::responses::SUPPORT
    }

    fn send(&self, body: Body, account: &Account) -> Result<EventStream, ProviderError> {
        let accounts =
            AccountStore::default_location().map_err(|e| ProviderError::auth(e.to_string()))?;
        ResponsesProvider::new(ChatGpt::new()?, accounts, &self.model, Settings::default())?
            .send(body, account)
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
        let options = self.options(options);
        let body = request_body(
            &self.model,
            &self.account,
            history,
            &options,
            &Settings::default(),
        )?;
        Ok(json!({"projection": "syzygy-responses-v1", "wire_body": body}))
    }
}

impl Engine {
    /// The options a request goes out with: the subscription sets its own
    /// reply limit, and the model's reasoning effort applies unless the
    /// request sets one.
    fn options(&self, options: &RequestOptions) -> RequestOptions {
        let mut options = options.clone();
        options.max_output_tokens = None;
        if options.reasoning_effort.is_none() {
            options.reasoning_effort = self.reasoning_effort.clone();
        }
        options
    }
}

/// The engine's provider for a ChatGPT subscription model.
/// The engine provider for a ChatGPT subscription, and its request bodies.
pub(crate) fn engine(
    provider: &Bound<'_, ChatGptSubscriptionProvider>,
) -> (Arc<dyn Transport>, Arc<dyn Wire>) {
    let provider = provider.get();
    let engine = Arc::new(Engine {
        model: provider.model.clone(),
        reasoning_effort: provider.reasoning_effort.clone(),
        account: provider.account.clone(),
    });
    (Arc::clone(&engine) as Arc<dyn Transport>, engine)
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<ChatGptSubscriptionProvider>()
}
