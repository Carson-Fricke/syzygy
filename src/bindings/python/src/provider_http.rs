//! Provider resources that close deterministically, classified provider
//! failures, and the environment API key source.

use pyo3::{prelude::*, types::PyDict};

pub(crate) struct CloseResource(Option<Py<PyAny>>);

impl CloseResource {
    pub(crate) fn new(resource: Bound<'_, PyAny>) -> Self {
        Self(Some(resource.unbind()))
    }

    pub(crate) fn close(&mut self, py: Python<'_>) -> PyResult<()> {
        if let Some(resource) = self.0.take() {
            resource.bind(py).call_method0("close")?;
        }
        Ok(())
    }
}

impl Drop for CloseResource {
    fn drop(&mut self) {
        if let Some(resource) = self.0.take() {
            Python::try_attach(|py| {
                if let Err(error) = resource.bind(py).call_method0("close") {
                    error.write_unraisable(py, Some(resource.bind(py)));
                }
            });
        }
    }
}

pub(crate) fn provider_failure(
    py: Python<'_>,
    name: &str,
    message: &str,
    fields: Option<&Bound<'_, PyDict>>,
    cause: Option<PyErr>,
) -> PyResult<PyErr> {
    let errors = crate::errors(py)?;
    let error = PyErr::from_value(errors.getattr(name)?.call((message,), fields)?);
    if cause.is_some() {
        error.set_cause(py, cause);
    }
    Ok(error)
}

#[pyclass(module = "syzygy", subclass)]
struct EnvironmentApiKeySource {
    variable: String,
}

#[pymethods]
impl EnvironmentApiKeySource {
    #[new]
    #[pyo3(signature = (variable = "OPENROUTER_API_KEY"))]
    fn new(variable: &str) -> Self {
        Self {
            variable: variable.to_owned(),
        }
    }

    fn key<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        py.import("os")?
            .getattr("environ")?
            .call_method1("get", (&self.variable, ""))
    }
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<EnvironmentApiKeySource>()
}
