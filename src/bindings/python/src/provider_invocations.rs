//! Provider messages, completion accounting, and invocation attribution.

mod declarations;
mod values;

use pyo3::{
    PyTraverseError, PyVisit,
    exceptions::{PyAttributeError, PyRuntimeError, PyValueError},
    prelude::*,
    types::{PyBool, PyBytes, PyDict, PyInt, PyList, PySet, PyString, PyTuple},
};
use sha2::{Digest, Sha256};

fn native(py: Python<'_>) -> PyResult<Bound<'_, PyModule>> {
    crate::native(py)
}

fn set<'py>(record: &Bound<'py, PyAny>, name: &str, value: &Bound<'py, PyAny>) -> PyResult<()> {
    record
        .py()
        .get_type::<PyAny>()
        .call_method1("__setattr__", (record, name, value))?;
    Ok(())
}

fn valid_text(value: &Bound<'_, PyAny>) -> PyResult<bool> {
    Ok(value.is_instance_of::<PyString>() && value.call_method0("strip")?.is_truthy()?)
}

fn role(value: &Bound<'_, PyAny>) -> PyResult<()> {
    if !PySet::new(value.py(), crate::binding().roles.iter().copied())?.contains(value)? {
        return Err(PyValueError::new_err(format!(
            "unsupported model role: {value}"
        )));
    }
    Ok(())
}

fn named_text(record: &Bound<'_, PyAny>, fields: &[&str]) -> PyResult<()> {
    for field in fields {
        if !valid_text(&record.getattr(*field)?)? {
            return Err(PyValueError::new_err(format!(
                "{field} must be a non-empty string"
            )));
        }
    }
    Ok(())
}

fn valid_token(value: &Bound<'_, PyAny>) -> PyResult<bool> {
    Ok(value.is_instance_of::<PyInt>() && !value.is_instance_of::<PyBool>() && !value.lt(0)?)
}

fn require_digest(record: &Bound<'_, PyAny>, name: &str) -> PyResult<()> {
    let value = record.getattr(name)?;
    let valid = value
        .cast::<PyString>()
        .ok()
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.len() == 64
                && value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
    if !valid {
        return Err(PyValueError::new_err(format!(
            "{name} must be a SHA-256 digest"
        )));
    }
    Ok(())
}

#[pyfunction]
fn content_digest(value: &Bound<'_, PyAny>) -> PyResult<String> {
    let py = value.py();
    if let Ok(bytes) = value.cast::<PyBytes>() {
        return Ok(format!("{:x}", Sha256::digest(bytes.as_bytes())));
    }
    let payload = if value.is_instance_of::<PyString>() {
        value.clone()
    } else {
        let options = PyDict::new(py);
        options.set_item("ensure_ascii", true)?;
        options.set_item("separators", (",", ":"))?;
        options.set_item("sort_keys", true)?;
        py.import("json")?
            .call_method("dumps", (value,), Some(&options))?
    };
    let encoded = payload
        .call_method1("encode", ("utf-8",))?
        .cast_into::<PyBytes>()?;
    Ok(format!("{:x}", Sha256::digest(encoded.as_bytes())))
}

fn utc<'py>(value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    value.call_method1(
        "astimezone",
        (value.py().import("datetime")?.getattr("UTC")?,),
    )
}

fn date(record: &Bound<'_, PyAny>, field: &str, kind: &str) -> PyResult<()> {
    let date = record.getattr(field)?;
    if date.getattr("tzinfo")?.is_none() || date.call_method0("utcoffset")?.is_none() {
        return Err(PyValueError::new_err(format!(
            "{kind} timestamp must include a timezone"
        )));
    }
    set(record, field, &utc(&date)?)
}

fn model_completion(record: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    let py = record.py();
    let message = record.getattr("message")?;
    if !message.is_instance(&native(py)?.getattr("ProviderMessage")?)?
        || message.getattr("role")?.ne("assistant")?
    {
        return Err(PyValueError::new_err(
            "completion must contain an assistant provider message",
        ));
    }
    named_text(record, &["model", "provider"])?;
    role(&record.getattr("role")?)?;
    for name in ["prompt_tokens", "completion_tokens"] {
        if !record.getattr(name)?.is_none() && !valid_token(&record.getattr(name)?)? {
            return Err(PyValueError::new_err(format!(
                "{name} must be a non-negative integer"
            )));
        }
    }
    Ok(py.None())
}

fn model_invocation(record: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    named_text(record, &["provider", "model", "version"])?;
    role(&record.getattr("role")?)?;
    require_digest(record, "request_digest")?;
    require_digest(record, "response_digest")?;
    date(record, "created_at", "invocation")?;
    Ok(record.py().None())
}

fn role_binding(record: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    role(&record.getattr("role")?)?;
    named_text(record, &["provider", "profile_id", "model"])?;
    let assigned = record.getattr("assigned_at")?;
    if assigned.getattr("tzinfo")?.is_none() || assigned.call_method0("utcoffset")?.is_none() {
        return Err(PyValueError::new_err(
            "assignment timestamp must include a timezone",
        ));
    }
    require_digest(record, "assignment_digest")?;
    set(record, "assigned_at", &utc(&assigned)?)?;
    Ok(record.py().None())
}

fn report(
    record: &Bound<'_, PyAny>,
    timestamp: (&str, &str),
    fields: &[(&str, &str)],
) -> PyResult<Py<PyAny>> {
    let py = record.py();
    let result = PyDict::new(py);
    result.set_item(
        timestamp.0,
        record
            .getattr(timestamp.1)?
            .call_method0("isoformat")?
            .call_method1("replace", ("+00:00", "Z"))?,
    )?;
    for (key, name) in fields {
        result.set_item(*key, record.getattr(*name)?)?;
    }
    Ok(result.into_any().unbind())
}

fn invocation_dict(record: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    report(
        record,
        ("createdAt", "created_at"),
        &[
            ("model", "model"),
            ("provider", "provider"),
            ("requestDigest", "request_digest"),
            ("responseDigest", "response_digest"),
            ("role", "role"),
            ("schemaVersion", "schema_version"),
            ("version", "version"),
        ],
    )
}

fn binding_dict(record: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    report(
        record,
        ("assignedAt", "assigned_at"),
        &[
            ("assignmentDigest", "assignment_digest"),
            ("model", "model"),
            ("profileId", "profile_id"),
            ("provider", "provider"),
            ("role", "role"),
            ("schemaVersion", "schema_version"),
        ],
    )
}

fn optional_attribute<'py>(value: &Bound<'py, PyAny>, name: &str) -> PyResult<Bound<'py, PyAny>> {
    match value.getattr(name) {
        Err(error) if error.is_instance_of::<PyAttributeError>(value.py()) => {
            Ok(value.py().None().into_bound(value.py()))
        }
        result => result,
    }
}

#[pyfunction(pass_module)]
#[pyo3(signature = (role, provider_profile, *, provider = None, model = None, clock = None))]
fn bind_role<'py>(
    module: &Bound<'py, PyModule>,
    role: &Bound<'py, PyAny>,
    provider_profile: &Bound<'py, PyAny>,
    provider: Option<&Bound<'py, PyAny>>,
    model: Option<&Bound<'py, PyAny>>,
    clock: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    self::role(role)?;
    let provider = match provider {
        Some(value) if value.is_truthy()? => value.clone(),
        _ => optional_attribute(provider_profile, "provider_name")?,
    };
    let model = match model {
        Some(value) if value.is_truthy()? => value.clone(),
        _ => {
            let deployment = optional_attribute(provider_profile, "model_deployment")?;
            if deployment.is_truthy()? {
                deployment
            } else {
                optional_attribute(provider_profile, "model")?
            }
        }
    };
    if !valid_text(&provider)? {
        return Err(PyValueError::new_err(
            "provider must be resolvable for the role binding",
        ));
    }
    if !valid_text(&model)? {
        return Err(PyValueError::new_err(
            "model must be resolvable for the role binding",
        ));
    }
    let assigned = match clock {
        Some(clock) => clock.call0()?,
        None => crate::utc_now(py)?,
    };
    let profile = provider_profile.getattr("profile_id")?;
    let audit = PyDict::new(py);
    audit.set_item("assignedAt", utc(&assigned)?.call_method0("isoformat")?)?;
    audit.set_item("model", &model)?;
    audit.set_item("profileId", &profile)?;
    audit.set_item("provider", &provider)?;
    audit.set_item("role", role)?;
    let binding = module.getattr("RoleBinding")?;
    binding.call1((
        role,
        provider,
        profile,
        model,
        assigned,
        content_digest(audit.as_any())?,
    ))
}

#[pyclass(module = "syzygy", subclass)]
struct InMemoryInvocationLedger {
    clock: Option<Py<PyAny>>,
    records: Option<Py<PyList>>,
}

impl InMemoryInvocationLedger {
    fn records<'a, 'py>(&'a self, py: Python<'py>) -> PyResult<&'a Bound<'py, PyList>> {
        self.records
            .as_ref()
            .map(|records| records.bind(py))
            .ok_or_else(|| PyRuntimeError::new_err("invocation ledger was cleared"))
    }
}

#[pymethods]
impl InMemoryInvocationLedger {
    #[new]
    #[pyo3(signature = (clock = None))]
    fn new(py: Python<'_>, clock: Option<Py<PyAny>>) -> Self {
        Self {
            clock,
            records: Some(PyList::empty(py).unbind()),
        }
    }

    #[pyo3(signature = (*, provider, model, version, role, request_digest, response_digest))]
    fn record<'py>(
        &self,
        provider: &Bound<'py, PyAny>,
        model: &Bound<'py, PyAny>,
        version: &Bound<'py, PyAny>,
        role: &Bound<'py, PyAny>,
        request_digest: &Bound<'py, PyAny>,
        response_digest: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = provider.py();
        let created = match &self.clock {
            Some(clock) => clock.bind(py).call0()?,
            None => crate::utc_now(py)?,
        };
        let invocation = native(py)?.getattr("ProviderInvocation")?.call1((
            provider,
            model,
            version,
            role,
            request_digest,
            response_digest,
            created,
        ))?;
        self.records(py)?.append(&invocation)?;
        Ok(invocation)
    }

    fn list<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(py, self.records(py)?.iter().collect::<Vec<_>>())
    }

    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.clock)?;
        visit.call(&self.records)
    }

    fn __clear__(&mut self) {
        self.clock = None;
        self.records = None;
    }
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    declarations::register(module)?;
    module.add_class::<InMemoryInvocationLedger>()?;
    module.add_function(wrap_pyfunction!(content_digest, module)?)?;
    module.add_function(wrap_pyfunction!(bind_role, module)?)?;
    module.add_function(wrap_pyfunction!(values::messages_payload, module)?)
}
