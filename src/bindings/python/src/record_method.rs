//! Bind native behavior to immutable Python record declarations used at the host boundary.

use std::ffi::CStr;

use pyo3::{
    exceptions::PyTypeError,
    prelude::*,
    types::{PyCFunction, PyDict, PyList, PyTuple},
};

pub(crate) fn frozen_record<'py>(
    py: Python<'py>,
    name: &str,
    fields: &Bound<'py, PyList>,
    namespace: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyAny>> {
    let options = PyDict::new(py);
    options.set_item("module", crate::binding().module)?;
    options.set_item("namespace", namespace)?;
    options.set_item("frozen", true)?;
    options.set_item("slots", true)?;
    py.import("dataclasses")?
        .getattr("make_dataclass")?
        .call((name, fields), Some(&options))
}

pub(crate) fn bind_record_method<'py>(
    py: Python<'py>,
    instance: Py<PyAny>,
    name: &'static CStr,
    handler: impl Fn(&Bound<'_, PyAny>) -> PyResult<Py<PyAny>> + Send + Sync + 'static,
) -> PyResult<Bound<'py, PyAny>> {
    let method = PyCFunction::new_closure(
        py,
        Some(name),
        None,
        move |args: &Bound<'_, PyTuple>, kwargs: Option<&Bound<'_, PyDict>>| {
            if !args.is_empty() || kwargs.is_some_and(|kwargs| !kwargs.is_empty()) {
                return Err(PyTypeError::new_err(format!(
                    "{}() takes no arguments",
                    name.to_string_lossy()
                )));
            }
            handler(instance.bind(args.py()))
        },
    )?;
    Ok(method.into_any())
}

pub(crate) type RecordCallback = fn(&Bound<'_, PyAny>) -> PyResult<Py<PyAny>>;

/// Bind a native callable that accepts arguments after the record or exception.
#[pyclass(module = "syzygy", frozen)]
pub(crate) struct NativeMethod(pub(crate) Py<PyAny>);

#[pymethods]
impl NativeMethod {
    fn __get__<'py>(
        &self,
        py: Python<'py>,
        instance: Option<&Bound<'py, PyAny>>,
        _owner: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        match instance {
            Some(instance) => py
                .import("types")?
                .getattr("MethodType")?
                .call1((self.0.bind(py), instance)),
            None => Ok(self.0.bind(py).clone()),
        }
    }
}

#[pyclass(module = "syzygy", frozen)]
pub(crate) struct RecordMethod {
    pub(crate) name: &'static CStr,
    pub(crate) call: RecordCallback,
}

#[pymethods]
impl RecordMethod {
    fn __call__(&self, record: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        (self.call)(record)
    }

    fn __get__<'py>(
        slf: &Bound<'py, Self>,
        instance: Option<Py<PyAny>>,
        _owner: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let Some(instance) = instance else {
            return Ok(slf.clone().into_any());
        };
        let method = slf.get();
        bind_record_method(slf.py(), instance, method.name, method.call)
    }
}
