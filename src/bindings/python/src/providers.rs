//! Raise a classified provider rejection as the host's exception.

use pyo3::{prelude::*, types::PyDict};

pub(crate) fn provider_error(
    py: Python<'_>,
    message: impl Into<String>,
    status: Option<&str>,
    transient: bool,
) -> PyResult<PyErr> {
    let args = PyDict::new(py);
    if let Some(status) = status {
        args.set_item(
            "status",
            py.import("builtins")?.getattr("int")?.call1((status,))?,
        )?;
    }
    args.set_item("transient", transient)?;
    let exception = crate::errors(py)?.getattr("ProviderRejectedError")?;
    Ok(PyErr::from_value(
        exception.call((message.into(),), Some(&args))?,
    ))
}
