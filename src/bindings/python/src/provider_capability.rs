//! Non-secret model profiles, provider capability evidence, and structural provider ports.

use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyBool, PyCFunction, PyDict, PyList, PyString},
};

use crate::{
    native, port_protocol,
    record_method::{NativeMethod, frozen_record},
};

pub(crate) const OPENROUTER: &str = "openrouter";
pub(crate) const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";

fn valid_identifier(value: &Bound<'_, PyAny>, extra: &[u8]) -> bool {
    value
        .cast::<PyString>()
        .ok()
        .and_then(|text| text.to_str().ok())
        .is_some_and(|text| {
            let bytes = text.as_bytes();
            !bytes.is_empty()
                && bytes.len() <= 128
                && bytes[0].is_ascii_alphanumeric()
                && bytes[1..]
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || extra.contains(byte))
        })
}

fn validate_identifiers(profile: &Bound<'_, PyAny>, fields: &[&str], extra: &[u8]) -> PyResult<()> {
    for field in fields {
        if !valid_identifier(&profile.getattr(*field)?, extra) {
            return Err(PyValueError::new_err(format!(
                "{field} must be a portable identifier"
            )));
        }
    }
    Ok(())
}

/// An HTTPS URL. A service URL has no credentials, query or fragment; with
/// `loopback`, plain HTTP is also allowed for a host on this machine.
fn validate_url(
    value: &Bound<'_, PyAny>,
    service: bool,
    loopback: bool,
    message: &'static str,
) -> PyResult<()> {
    let py = value.py();
    let parsed = py
        .import("urllib.parse")?
        .call_method1("urlsplit", (value,))?;
    let host = parsed.getattr("hostname")?;
    let local = loopback
        && !host.is_none()
        && (host.eq("localhost")?
            || py
                .import("ipaddress")?
                .call_method1("ip_address", (&host,))
                .and_then(|address| address.getattr("is_loopback")?.is_truthy())
                .unwrap_or(false));
    let scheme = parsed.getattr("scheme")?;
    if !(scheme.eq("https")? || (local && scheme.eq("http")?))
        || host.is_none()
        || (service
            && (!parsed.getattr("username")?.is_none()
                || !parsed.getattr("password")?.is_none()
                || parsed.getattr("query")?.is_truthy()?
                || parsed.getattr("fragment")?.is_truthy()?))
    {
        return Err(PyValueError::new_err(message));
    }
    Ok(())
}

#[pyfunction]
fn validate_openrouter(profile: &Bound<'_, PyAny>) -> PyResult<()> {
    let extra = b"._/@:-";
    validate_identifiers(profile, &["profile_id", "model"], extra)?;
    let cap = profile.getattr("max_output_tokens")?;
    if cap.is_instance_of::<PyBool>() || !cap.is_instance_of::<pyo3::types::PyInt>() || cap.lt(1)? {
        return Err(PyValueError::new_err(
            "max_output_tokens must be a positive integer",
        ));
    }
    let effort = profile.getattr("reasoning_effort")?;
    if !effort.is_none() {
        let values = pyo3::types::PyFrozenSet::new(
            profile.py(),
            ["none", "minimal", "low", "medium", "high", "xhigh", "max"],
        )?;
        if !values.contains(&effort)? {
            return Err(PyValueError::new_err(
                "reasoning_effort must be an OpenRouter effort",
            ));
        }
    }
    let upstream = profile.getattr("upstream_provider")?;
    if !upstream.is_none() && !valid_identifier(&upstream, extra) {
        return Err(PyValueError::new_err(
            "upstream_provider must be an OpenRouter endpoint tag",
        ));
    }
    validate_url(
        &profile.getattr("base_url")?,
        true,
        true,
        "OpenRouter base URL must be an HTTPS service URL",
    )?;
    validate_url(
        &profile.getattr("app_referer")?,
        false,
        false,
        "app_referer must be an HTTPS URL",
    )?;
    let title = profile.getattr("app_title")?;
    if !title.is_instance_of::<PyString>() || !title.call_method0("strip")?.is_truthy()? {
        return Err(PyValueError::new_err(
            "app_title must be a non-empty string",
        ));
    }
    Ok(())
}

#[pyfunction]
fn openrouter_name(_profile: &Bound<'_, PyAny>) -> &'static str {
    OPENROUTER
}

pub(crate) struct Status<'a, 'py> {
    pub(crate) provider: &'static str,
    pub(crate) profile_id: Option<&'a Bound<'py, PyAny>>,
    pub(crate) available: bool,
    pub(crate) authenticated: bool,
    pub(crate) reason: &'static str,
}

impl<'py> Status<'_, 'py> {
    fn auth(&self, module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
        module.getattr("ProviderAuthStatus")?.call1((
            self.provider,
            self.profile_id,
            self.available,
            self.authenticated,
            self.reason,
        ))
    }

    pub(crate) fn snapshot(
        &self,
        py: Python<'py>,
        deployment: Option<&Bound<'py, PyAny>>,
        model_available: bool,
        model_reason: &'static str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let module = native(py)?;
        let model = module.getattr("ModelCapabilityStatus")?.call1((
            self.provider,
            self.profile_id,
            deployment,
            model_available,
            model_reason,
        ))?;
        module
            .getattr("ProviderCapabilitySnapshot")?
            .call1((self.auth(&module)?, (model,)))
    }
}

fn add_record(
    module: &Bound<'_, PyModule>,
    name: &str,
    fields: &Bound<'_, PyList>,
    namespace: &Bound<'_, PyDict>,
) -> PyResult<()> {
    module.add(name, frozen_record(module.py(), name, fields, namespace)?)
}

fn set_method<'py>(
    fields: &Bound<'py, PyDict>,
    name: &str,
    method: Bound<'py, PyCFunction>,
) -> PyResult<()> {
    fields.set_item(
        name,
        Py::new(fields.py(), NativeMethod(method.into_any().unbind()))?,
    )
}

fn set_property<'py>(
    fields: &Bound<'py, PyDict>,
    name: &str,
    method: Bound<'py, PyCFunction>,
) -> PyResult<()> {
    fields.set_item(
        name,
        fields
            .py()
            .import("builtins")?
            .getattr("property")?
            .call1((method,))?,
    )
}

fn auth_records(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    let string = py.get_type::<PyString>();
    let boolean = py.get_type::<PyBool>();
    let optional_string = string.call_method1("__or__", (py.None().into_bound(py).get_type(),))?;
    let literal = py.import("typing")?.getattr("Literal")?;
    let reason = literal.get_item((
        "ready",
        "not_configured",
        "authentication_unavailable",
        "provider_unreachable",
        "provider_unavailable",
        "model_unavailable",
    ))?;
    let version = literal.get_item(1)?;
    module.add("CapabilityReason", &reason)?;
    let fields = PyList::empty(py);
    fields.append(("provider", &string))?;
    fields.append(("profile_id", &optional_string))?;
    fields.append(("available", &boolean))?;
    fields.append(("authenticated", &boolean))?;
    fields.append(("reason", &reason))?;
    fields.append(("schema_version", &version, 1))?;
    let namespace = PyDict::new(py);
    add_record(module, "ProviderAuthStatus", &fields, &namespace)?;
    let fields = PyList::empty(py);
    fields.append(("provider", &string))?;
    fields.append(("profile_id", &optional_string))?;
    fields.append(("model_deployment", &optional_string))?;
    fields.append(("available", &boolean))?;
    fields.append(("reason", &reason))?;
    fields.append(("schema_version", &version, 1))?;
    add_record(module, "ModelCapabilityStatus", &fields, &namespace)?;
    let models = py
        .get_type::<pyo3::types::PyTuple>()
        .get_item((module.getattr("ModelCapabilityStatus")?, py.Ellipsis()))?;
    let fields = PyList::empty(py);
    fields.append(("auth", module.getattr("ProviderAuthStatus")?))?;
    fields.append(("models", models))?;
    fields.append(("schema_version", version, 1))?;
    add_record(module, "ProviderCapabilitySnapshot", &fields, &namespace)
}

fn profiles(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    let string = py.get_type::<PyString>();
    let boolean = py.get_type::<PyBool>();
    let optional_string = string.call_method1("__or__", (py.None().into_bound(py).get_type(),))?;
    let fields = PyList::empty(py);
    fields.append(("profile_id", &string))?;
    fields.append(("model", &string))?;
    fields.append(("base_url", &string, DEFAULT_BASE_URL))?;
    fields.append(("app_referer", &string, crate::binding().referer))?;
    fields.append(("app_title", &string, crate::binding().title))?;
    fields.append(("enabled", &boolean, true))?;
    fields.append((
        "max_output_tokens",
        py.get_type::<pyo3::types::PyInt>(),
        32768,
    ))?;
    fields.append(("reasoning_effort", &optional_string, py.None()))?;
    fields.append(("upstream_provider", optional_string, py.None()))?;
    let namespace = PyDict::new(py);
    set_method(
        &namespace,
        "__post_init__",
        wrap_pyfunction!(validate_openrouter, py)?,
    )?;
    set_property(
        &namespace,
        "provider_name",
        wrap_pyfunction!(openrouter_name, py)?,
    )?;
    add_record(module, "OpenRouterProfile", &fields, &namespace)?;
    module.add("DEFAULT_BASE_URL", DEFAULT_BASE_URL)
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    auth_records(module)?;
    profiles(module)?;
    for (name, methods, properties) in [
        (
            "ModelProvider",
            &["preflight"][..],
            &["provider_name", "profile_id"][..],
        ),
        ("EnvironmentKeySource", &["key"][..], &[][..]),
    ] {
        port_protocol::register(module, name, methods, properties)?;
    }
    Ok(())
}
