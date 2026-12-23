//! Embeddable Python session values and model bindings. The embedding module
//! supplies its own naming and error classes. All decisions about provider
//! projection, native replay and completion status stay on the Syzygy side.

pub mod configuration;
mod contracts;
pub mod json_codec;
pub mod messages;
mod model_families;
mod port_protocol;
mod provider_adapter;
mod provider_capability;
mod provider_chatgpt;
mod provider_http;
mod provider_invocations;
mod provider_jev;
mod provider_openrouter;
mod provider_projection;
mod provider_python;
mod provider_reasoning;
mod provider_syzygy;
mod providers;
pub mod reads;
mod record_method;

use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyDict, PyStringMethods},
};
use runtime::contracts::model::Transport;
use std::sync::{Arc, OnceLock};

/// Declare the identity and Python API of the embedding extension once,
/// when registering the classes that belong to it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    pub module: &'static str,
    pub errors: &'static str,
    pub tool_namespace: &'static str,
    pub replay_scope: &'static str,
    pub roles: &'static [&'static str],
    pub referer: &'static str,
    pub title: &'static str,
}

static BINDING: OnceLock<Binding> = OnceLock::new();

fn binding() -> &'static Binding {
    BINDING
        .get()
        .expect("Python provider bindings must be registered first")
}

fn native(py: Python<'_>) -> PyResult<Bound<'_, PyModule>> {
    py.import(binding().module)
}

fn errors(py: Python<'_>) -> PyResult<Bound<'_, PyModule>> {
    py.import(binding().errors)
}

pub fn engine_provider(model: &Bound<'_, PyAny>) -> PyResult<Arc<dyn Transport>> {
    Ok(model
        .cast::<provider_adapter::NativeSessionAdapter>()?
        .get()
        .engine_provider())
}

fn invalid_input(error: impl std::fmt::Display) -> PyErr {
    PyValueError::new_err(error.to_string())
}

/// A new dict holding `data`'s items.
pub(crate) fn copy_payload<'py>(
    py: Python<'py>,
    data: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyDict>> {
    let payload = PyDict::new(py);
    if let Some(data) = data {
        payload.call_method1("update", (data,))?;
    }
    Ok(payload)
}

#[pyfunction]
fn utc_now(py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
    let datetime = py.import("datetime")?;
    datetime
        .getattr("datetime")?
        .call_method1("now", (datetime.getattr("UTC")?,))
}

fn frozen(py: Python<'_>, name: &str, operation: &str) -> PyResult<()> {
    let error = py.import("dataclasses")?.getattr("FrozenInstanceError")?;
    Err(PyErr::from_value(
        error.call1((format!("cannot {operation} field '{name}'"),))?,
    ))
}

fn repr_fields(name: &str, fields: &Bound<'_, PyDict>) -> PyResult<String> {
    let mut rendered = Vec::with_capacity(fields.len());
    for (key, value) in fields.iter() {
        rendered.push(format!(
            "{}={}",
            key.extract::<&str>()?,
            value.repr()?.to_str()?
        ));
    }
    Ok(format!("{name}({})", rendered.join(", ")))
}

#[cfg(feature = "evals")]
pub mod evals;

pub fn register(module: &Bound<'_, PyModule>, config: Binding) -> PyResult<()> {
    if *BINDING.get_or_init(|| config) != config {
        return Err(invalid_input(
            "a different embedding module already registered these types",
        ));
    }
    module.add_function(wrap_pyfunction!(provider_metadata, module)?)?;
    module.add_function(wrap_pyfunction!(provider_status_is_transient, module)?)?;
    module.add_class::<configuration::Specification>()?;
    module.add_class::<configuration::Configuration>()?;
    messages::register(module)?;
    module.add_class::<contracts::PyOutputDelta>()?;
    provider_reasoning::register(module)?;
    provider_invocations::register(module)?;
    provider_capability::register(module)?;
    provider_openrouter::register(module)?;
    provider_http::register(module)?;
    provider_jev::register(module)?;
    model_families::register(module)?;
    provider_adapter::register(module)?;
    provider_chatgpt::register(module)?;
    module.add_function(wrap_pyfunction!(
        provider_projection::project_native_messages,
        module
    )?)?;

    for item in module.dict().values() {
        if item.is_instance_of::<pyo3::types::PyType>()
            && item.getattr("__module__")?.eq("syzygy")?
        {
            item.setattr("__module__", config.module)?;
        }
    }
    Ok(())
}

/// Keep provider-private replay opaque to Python application code.
#[pyfunction]
fn provider_metadata<'py>(
    replay: &Bound<'py, PyAny>,
    origin: (String, String),
) -> PyResult<Bound<'py, PyDict>> {
    use serde_json::{Value, json};
    let py = replay.py();
    let value = json_codec::to_value(replay)?;
    let mut result = serde_json::Map::new();
    let (continuation, mut metadata) = if let Some(meta) = value.get("metadata") {
        let retained = value.get("fields").filter(|v| v.is_object()).map(|fields| {
            json!({
                "provider":value["provider"], "model":value["model"], "fields":fields
            })
        });
        (retained, meta.clone())
    } else {
        let retained = json!({"provider":origin.0, "model":origin.1,
            "fields":{(provider_syzygy::REPLAY):value.to_string()}});
        (
            Some(retained),
            json!({
                "upstream_provider":value["upstream_provider"],
                "generation_id": value["id"], "finish_reason":value["finish_reason"]
            }),
        )
    };
    if ["upstream_provider", "generation_id", "finish_reason"]
        .iter()
        .any(|key| !metadata[*key].is_null())
    {
        metadata["model_family"] = json!("generic");
        metadata["family_adapter_version"] = json!("1");
        result.insert("provider_metadata".into(), metadata);
    }
    if continuation.is_some() || !result.is_empty() {
        result.insert(
            "provider_continuation".into(),
            continuation.unwrap_or(Value::Null),
        );
    }
    json_codec::object(py, &result)
}

/// Default for a custom provider that reports only an HTTP status.
#[pyfunction]
fn provider_status_is_transient(status: u16) -> bool {
    syzygy_provider_projection::http_failure(status, None, "").is_transient()
}

/// One-shot Python streams report the same outcome and counts as engine turns.
fn account_failure(
    py: Python<'_>,
    raised: PyErr,
    error: &runtime::contracts::model::ProviderError,
) -> PyErr {
    let value = raised.value(py);
    let _ = value.setattr("outcome", error.outcome().as_str());
    let _ = value.setattr("recoverable", error.is_transient());
    if let Some(usage) = &error.usage
        && let Ok(counts) = json_codec::to_python(py, &serde_json::json!(usage))
    {
        let _ = value.setattr("usage", counts);
    }
    raised
}

pub use syzygy_plain as plain;
