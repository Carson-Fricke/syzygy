//! Validate result data and convert between frozen Python views and ordered JSON.
use crate::invalid_input;
use pyo3::{
    exceptions::PyRecursionError,
    prelude::*,
    sync::PyOnceLock,
    types::{PyBool, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple},
};
use serde_json::{Map, Number, Value};

static MAPPING: PyOnceLock<Py<PyAny>> = PyOnceLock::new();

pub fn is_mapping(value: &Bound<'_, PyAny>) -> PyResult<bool> {
    let py = value.py();
    let mapping = MAPPING.get_or_try_init(py, || {
        py.import("collections.abc")?
            .getattr("Mapping")
            .map(Bound::unbind)
    })?;
    value.is_instance(mapping.bind(py))
}

// Use an explicit stack so deeply nested or cyclic result data reaches
// Python's recursion limit without exhausting Rust's call stack.
enum JsonStep<'py> {
    Visit(Bound<'py, PyAny>, usize),
    Map(Vec<Bound<'py, PyAny>>),
    Sequence(usize),
}

pub(super) fn json_value<'py>(
    value: &Bound<'py, PyAny>,
    immutable: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let py = value.py();
    let limit = py
        .import("sys")?
        .call_method0("getrecursionlimit")?
        .extract::<usize>()?;
    let mut steps = vec![JsonStep::Visit(value.clone(), 1)];
    let mut values = Vec::new();
    while let Some(step) = steps.pop() {
        match step {
            JsonStep::Visit(value, depth) => {
                if depth >= limit {
                    return Err(PyRecursionError::new_err("result exceeds recursion limit"));
                }
                if is_mapping(&value)? {
                    let keys = value.try_iter()?.collect::<PyResult<Vec<_>>>()?;
                    if keys.iter().any(|key| !key.is_instance_of::<PyString>()) {
                        return Err(invalid_input("result keys must be strings"));
                    }
                    let items = keys
                        .iter()
                        .map(|key| value.get_item(key))
                        .collect::<PyResult<Vec<_>>>()?;
                    steps.push(JsonStep::Map(keys));
                    steps.extend(
                        items
                            .into_iter()
                            .rev()
                            .map(|item| JsonStep::Visit(item, depth + 1)),
                    );
                } else if value.is_instance_of::<PyList>() || value.is_instance_of::<PyTuple>() {
                    let items = value.try_iter()?.collect::<PyResult<Vec<_>>>()?;
                    steps.push(JsonStep::Sequence(items.len()));
                    steps.extend(
                        items
                            .into_iter()
                            .rev()
                            .map(|item| JsonStep::Visit(item, depth + 1)),
                    );
                } else if value.is_none()
                    || value.is_instance_of::<PyString>()
                    || value.is_instance_of::<PyInt>()
                    || (value.is_instance_of::<PyFloat>() && value.extract::<f64>()?.is_finite())
                {
                    values.push(value);
                } else {
                    return Err(invalid_input("result must contain only finite JSON values"));
                }
            }
            JsonStep::Map(keys) => {
                let mapping = PyDict::new(py);
                let start = values.len() - keys.len();
                for (key, item) in keys.into_iter().zip(values.drain(start..)) {
                    mapping.set_item(key, item)?;
                }
                if immutable {
                    values.push(
                        py.import("types")?
                            .getattr("MappingProxyType")?
                            .call1((mapping,))?,
                    );
                } else {
                    values.push(mapping.into_any());
                }
            }
            JsonStep::Sequence(count) => {
                let items = values.drain(values.len() - count..);
                let sequence = if immutable {
                    PyTuple::new(py, items)?.into_any()
                } else {
                    PyList::new(py, items)?.into_any()
                };
                values.push(sequence);
            }
        }
    }
    Ok(values.pop().expect("one projected JSON value"))
}

enum DataStep<'py> {
    Visit(Bound<'py, PyAny>),
    Object(Vec<String>),
    Array(usize),
}

/// The JSON data of a result view `json_value` already checked, keeping its
/// key order and writing numbers as Python's `json` module does.
pub(super) fn json_data(view: &Bound<'_, PyAny>) -> PyResult<Map<String, Value>> {
    let py = view.py();
    let int = py.get_type::<PyInt>();
    let float = py.get_type::<PyFloat>();
    let mut steps = vec![DataStep::Visit(view.clone())];
    let mut values = Vec::new();
    while let Some(step) = steps.pop() {
        match step {
            DataStep::Visit(value) => {
                if is_mapping(&value)? {
                    let mut keys = Vec::new();
                    let mut items = Vec::new();
                    for key in value.try_iter()? {
                        let key = key?;
                        items.push(value.get_item(&key)?);
                        keys.push(key.extract::<String>()?);
                    }
                    steps.push(DataStep::Object(keys));
                    steps.extend(items.into_iter().rev().map(DataStep::Visit));
                } else if value.is_instance_of::<PyTuple>() || value.is_instance_of::<PyList>() {
                    let items = value.try_iter()?.collect::<PyResult<Vec<_>>>()?;
                    steps.push(DataStep::Array(items.len()));
                    steps.extend(items.into_iter().rev().map(DataStep::Visit));
                } else if value.is_none() {
                    values.push(Value::Null);
                } else if value.is_instance_of::<PyBool>() {
                    values.push(Value::Bool(value.is_truthy()?));
                } else if value.is_instance_of::<PyString>() {
                    values.push(Value::String(value.extract()?));
                } else {
                    let number = if value.is_instance_of::<PyInt>() {
                        int.call_method1("__repr__", (&value,))?
                    } else {
                        float.call_method1("__repr__", (&value,))?
                    };
                    let number = number.extract::<&str>()?.parse::<Number>();
                    values.push(Value::Number(number.map_err(invalid_input)?));
                }
            }
            DataStep::Object(keys) => {
                let start = values.len() - keys.len();
                let object = keys.into_iter().zip(values.drain(start..)).collect();
                values.push(Value::Object(object));
            }
            DataStep::Array(count) => {
                let items = values.split_off(values.len() - count);
                values.push(Value::Array(items));
            }
        }
    }
    match values.pop() {
        Some(Value::Object(object)) => Ok(object),
        _ => Err(invalid_input("result must be a mapping")),
    }
}
