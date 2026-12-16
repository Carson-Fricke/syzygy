//! Detach opaque provider continuations and project their readable fields.

use pyo3::{
    exceptions::PyRecursionError,
    prelude::*,
    types::{PyDict, PyFloat, PyInt, PyList, PyString, PyTuple},
};
use runtime::projection::{REASONING_DETAILS, SCALAR_REASONING_FIELDS, readable_block_field};

use crate::providers::provider_error;

fn rejected(py: Python<'_>, message: &str) -> PyErr {
    provider_error(py, message, None, false).unwrap_or_else(|error| error)
}

fn array(value: &Bound<'_, PyAny>) -> bool {
    value.is_instance_of::<PyList>() || value.is_instance_of::<PyTuple>()
}

enum CopyFrame<'py> {
    Value(Bound<'py, PyAny>, usize),
    Object(Vec<Bound<'py, PyAny>>),
    Array(usize),
}

struct ContinuationCodec<'py> {
    mapping: Bound<'py, PyAny>,
    proxy: Option<Bound<'py, PyAny>>,
    depth_limit: usize,
}

impl<'py> ContinuationCodec<'py> {
    fn new(py: Python<'py>, frozen: bool) -> PyResult<Self> {
        let mapping = py.import("collections.abc")?.getattr("Mapping")?;
        let proxy = if frozen {
            Some(py.import("types")?.getattr("MappingProxyType")?)
        } else {
            None
        };
        let depth_limit = py
            .import("sys")?
            .call_method0("getrecursionlimit")?
            .extract()?;
        Ok(Self {
            mapping,
            proxy,
            depth_limit,
        })
    }

    fn output_object(&self, object: Bound<'py, PyDict>) -> PyResult<Bound<'py, PyAny>> {
        match &self.proxy {
            Some(proxy) => proxy.call1((object,)),
            None => Ok(object.into_any()),
        }
    }

    fn copy(&self, value: Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        let py = value.py();
        let mut stack = vec![CopyFrame::Value(value, 0)];
        let mut copied = Vec::new();
        while let Some(frame) = stack.pop() {
            match frame {
                CopyFrame::Value(value, depth) => {
                    if depth >= self.depth_limit {
                        return Err(PyRecursionError::new_err(
                            "maximum recursion depth exceeded",
                        ));
                    }
                    if value.is_instance(&self.mapping)? {
                        let mut keys = Vec::new();
                        let mut entries = Vec::new();
                        for entry in value.call_method0("items")?.try_iter()? {
                            let (key, item): (Bound<'py, PyAny>, Bound<'py, PyAny>) =
                                entry?.extract()?;
                            if !key.is_instance_of::<PyString>() {
                                return Err(rejected(
                                    py,
                                    "provider continuation keys must be strings",
                                ));
                            }
                            keys.push(key);
                            entries.push(item);
                        }
                        stack.push(CopyFrame::Object(keys));
                        stack.extend(
                            entries
                                .into_iter()
                                .rev()
                                .map(|item| CopyFrame::Value(item, depth + 1)),
                        );
                    } else if array(&value) {
                        let items = value.try_iter()?.collect::<PyResult<Vec<_>>>()?;
                        stack.push(CopyFrame::Array(items.len()));
                        stack.extend(
                            items
                                .into_iter()
                                .rev()
                                .map(|item| CopyFrame::Value(item, depth + 1)),
                        );
                    } else if value.is_none()
                        || value.is_instance_of::<PyString>()
                        || value.is_instance_of::<PyInt>()
                        || value
                            .cast::<PyFloat>()
                            .is_ok_and(|value| value.value().is_finite())
                    {
                        copied.push(value);
                    } else {
                        return Err(rejected(
                            py,
                            "provider continuation must contain finite JSON values",
                        ));
                    }
                }
                CopyFrame::Object(keys) => {
                    let values = copied.split_off(copied.len() - keys.len());
                    let object = PyDict::new(py);
                    for (key, value) in keys.into_iter().zip(values) {
                        object.set_item(key, value)?;
                    }
                    copied.push(self.output_object(object)?);
                }
                CopyFrame::Array(size) => {
                    let values = copied.split_off(copied.len() - size);
                    let output = if self.proxy.is_some() {
                        PyTuple::new(py, values)?.into_any()
                    } else {
                        PyList::new(py, values)?.into_any()
                    };
                    copied.push(output);
                }
            }
        }
        copied
            .pop()
            .ok_or_else(|| rejected(py, "provider continuation copy produced no value"))
    }

    fn fields(&self, message: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyDict>> {
        let py = message.py();
        let result = PyDict::new(py);
        for name in SCALAR_REASONING_FIELDS
            .into_iter()
            .chain([REASONING_DETAILS])
        {
            if !message.contains(name)? {
                continue;
            }
            let value = message.get_item(name)?;
            if value.is_none() {
                continue;
            }
            if name == REASONING_DETAILS {
                let malformed = || rejected(py, "provider emitted malformed reasoning details");
                if !array(&value) {
                    return Err(malformed());
                }
                for block in value.try_iter()? {
                    if !block?.is_instance(&self.mapping)? {
                        return Err(malformed());
                    }
                }
            } else if !value.is_instance_of::<PyString>() {
                return Err(rejected(py, "provider emitted non-text reasoning"));
            }
            result.set_item(name, self.copy(value)?)?;
        }
        Ok(result)
    }
}

#[pyfunction]
pub(crate) fn reasoning_fields<'py>(message: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyDict>> {
    ContinuationCodec::new(message.py(), false)?.fields(message)
}

#[pyfunction]
pub(crate) fn freeze_continuation<'py>(fields: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let codec = ContinuationCodec::new(fields.py(), true)?;
    let frozen = codec.fields(fields)?;
    if let Some(replay) = fields
        .call_method1("get", (crate::provider_syzygy::REPLAY,))?
        .extract::<Option<String>>()?
    {
        frozen.set_item(crate::provider_syzygy::REPLAY, replay)?;
    }
    codec.output_object(frozen)
}

#[pyfunction]
pub(crate) fn reasoning_text<'py>(fields: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyString>> {
    let py = fields.py();
    for name in SCALAR_REASONING_FIELDS {
        let value = fields.call_method1("get", (name,))?;
        if let Ok(value) = value.cast_into::<PyString>()
            && value.is_truthy()?
        {
            return Ok(value);
        }
    }
    let empty = PyString::new(py, "");
    let details = fields.call_method1("get", (REASONING_DETAILS,))?;
    if !array(&details) {
        return Ok(empty);
    }
    let mapping = py.import("collections.abc")?.getattr("Mapping")?;
    let mut parts = Vec::new();
    for block in details.try_iter()? {
        let block = block?;
        if !block.is_instance(&mapping)? {
            continue;
        }
        let kind = block.call_method1("get", ("type",))?.str()?;
        if let Some(name) = kind.to_str().ok().and_then(readable_block_field)
            && let Ok(part) = block.call_method1("get", (name,))?.cast_into::<PyString>()
        {
            parts.push(part);
        }
    }
    Ok(empty
        .call_method1("join", (parts,))?
        .cast_into::<PyString>()?)
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(reasoning_fields, module)?)?;
    module.add_function(wrap_pyfunction!(freeze_continuation, module)?)?;
    module.add_function(wrap_pyfunction!(reasoning_text, module)?)
}
