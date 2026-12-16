//! Exact canonical JSON encoding shared by local durable projections.

use pyo3::{
    prelude::*,
    types::{PyBytes, PyDict},
};

pub(crate) fn canonical_json<'py>(value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyBytes>> {
    json_bytes_with_ascii(value, true)
}

pub(crate) fn json_bytes_with_ascii<'py>(
    value: &Bound<'py, PyAny>,
    ensure_ascii: bool,
) -> PyResult<Bound<'py, PyBytes>> {
    let py = value.py();
    let args = PyDict::new(py);
    args.set_item("allow_nan", false)?;
    args.set_item("ensure_ascii", ensure_ascii)?;
    args.set_item("separators", (",", ":"))?;
    args.set_item("sort_keys", true)?;
    // Frozen views (mapping proxies) are mappings like any other.
    args.set_item("default", py.get_type::<PyDict>())?;
    Ok(py
        .import("json")?
        .call_method("dumps", (value,), Some(&args))?
        .call_method1("encode", ("utf-8",))?
        .cast_into::<PyBytes>()?)
}

use pyo3::{
    exceptions::PyValueError,
    types::{PyBool, PyFloat, PyInt, PyList, PyString},
};
use serde_json::{Map, Value};

/// A JSON value from Python's JSON encoding of `value`.
pub fn to_value(value: &Bound<'_, PyAny>) -> PyResult<Value> {
    let py = value.py();
    let options = PyDict::new(py);
    options.set_item("allow_nan", false)?;
    options.set_item("ensure_ascii", false)?;
    // Frozen views (mapping proxies) are mappings like any other.
    options.set_item("default", py.get_type::<PyDict>())?;
    let text: String = py
        .import("json")?
        .call_method("dumps", (value,), Some(&options))?
        .extract()?;
    serde_json::from_str(&text).map_err(|error| PyValueError::new_err(error.to_string()))
}

/// Python's value for JSON, as `json.loads` decodes it.
pub fn to_python<'py>(py: Python<'py>, value: &Value) -> PyResult<Bound<'py, PyAny>> {
    Ok(match value {
        Value::Null => py.None().into_bound(py),
        Value::Bool(value) => PyBool::new(py, *value).to_owned().into_any(),
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                PyInt::new(py, value).into_any()
            } else if let Some(value) = number.as_u64() {
                PyInt::new(py, value).into_any()
            } else {
                PyFloat::new(py, number.as_f64().unwrap_or(f64::NAN)).into_any()
            }
        }
        Value::String(text) => PyString::new(py, text).into_any(),
        Value::Array(items) => {
            let list = PyList::empty(py);
            for item in items {
                list.append(to_python(py, item)?)?;
            }
            list.into_any()
        }
        Value::Object(fields) => object(py, fields)?.into_any(),
    })
}

pub fn object<'py>(py: Python<'py>, fields: &Map<String, Value>) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    for (key, value) in fields {
        dict.set_item(key, to_python(py, value)?)?;
    }
    Ok(dict)
}
