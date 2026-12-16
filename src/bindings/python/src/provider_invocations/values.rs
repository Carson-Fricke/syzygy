//! Validate native provider messages and preserve their exact transport shape.

use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyDict, PyList, PySet, PyString, PyTuple},
};

use crate::provider_reasoning::{freeze_continuation, reasoning_fields, reasoning_text};

use super::{native, set, valid_text};

const CHAT_ROLES: [&str; 4] = ["system", "user", "assistant", "tool"];

pub(super) fn tool_call(record: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    for field in ["id", "name"] {
        if !valid_text(&record.getattr(field)?)? {
            return Err(PyValueError::new_err(format!(
                "tool call {field} must be non-empty text"
            )));
        }
    }
    if !record.getattr("arguments")?.is_instance_of::<PyString>() {
        return Err(PyValueError::new_err(
            "tool call arguments must be a JSON string",
        ));
    }
    Ok(record.py().None())
}

pub(super) fn call_wire(record: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    let py = record.py();
    let function = PyDict::new(py);
    function.set_item("name", record.getattr("name")?)?;
    function.set_item("arguments", record.getattr("arguments")?)?;
    let result = PyDict::new(py);
    result.set_item("id", record.getattr("id")?)?;
    result.set_item("type", "function")?;
    result.set_item("function", function)?;
    Ok(result.into_any().unbind())
}

pub(super) fn message(record: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    let py = record.py();
    let role = record.getattr("role")?;
    if !PySet::new(py, CHAT_ROLES)?.contains(&role)? {
        return Err(PyValueError::new_err(format!(
            "unsupported chat message role: {role}"
        )));
    }
    let content = record.getattr("content")?;
    if !content.is_instance_of::<PyString>() {
        return Err(PyValueError::new_err("chat message content must be text"));
    }
    let reasoning = record.getattr("display_reasoning")?;
    if !reasoning.is_none() && !reasoning.is_instance_of::<PyString>() {
        return Err(PyValueError::new_err("display reasoning must be text"));
    }
    let tools = py
        .get_type::<PyTuple>()
        .call1((record.getattr("tool_calls")?,))?;
    set(record, "tool_calls", &tools)?;
    let assistant = role.eq("assistant")?;
    let continuation = record.getattr("continuation")?;
    if !continuation.is_none() {
        if !assistant {
            return Err(PyValueError::new_err(
                "only assistant messages may carry continuation",
            ));
        }
        set(record, "continuation", &freeze_continuation(&continuation)?)?;
    }
    let call_type = native(py)?.getattr("ToolCall")?;
    for call in tools.try_iter()? {
        if !call?.is_instance(&call_type)? {
            return Err(PyValueError::new_err(
                "tool_calls must contain ToolCall values",
            ));
        }
    }
    let call = record.getattr("tool_call_id")?;
    if role.eq("tool")? {
        if !valid_text(&call)? {
            return Err(PyValueError::new_err(
                "tool messages require a non-empty tool_call_id",
            ));
        }
    } else if !call.is_none() {
        return Err(PyValueError::new_err(
            "only tool messages may carry a tool_call_id",
        ));
    }
    if !assistant {
        if tools.is_truthy()? {
            return Err(PyValueError::new_err(
                "only assistant messages may carry tool_calls",
            ));
        }
        if !content.call_method0("strip")?.is_truthy()? {
            return Err(PyValueError::new_err(
                "chat message content must be non-empty",
            ));
        }
    }
    Ok(py.None())
}

pub(super) fn readable_reasoning(record: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    let reasoning = record.getattr("display_reasoning")?;
    if !reasoning.is_none() {
        return Ok(reasoning.unbind());
    }
    let continuation = record.getattr("continuation")?;
    let visible = if continuation.is_truthy()? {
        continuation
    } else {
        PyDict::new(record.py()).into_any()
    };
    Ok(reasoning_text(&visible)?.into_any().unbind())
}

pub(super) fn message_wire(record: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    let py = record.py();
    let wire = PyDict::new(py);
    wire.set_item("role", record.getattr("role")?)?;
    wire.set_item("content", record.getattr("content")?)?;
    let calls = record.getattr("tool_calls")?;
    if calls.is_truthy()? {
        let encoded = calls
            .try_iter()?
            .map(|call| call?.call_method0("as_wire"))
            .collect::<PyResult<Vec<_>>>()?;
        wire.set_item("tool_calls", PyList::new(py, encoded)?)?;
    }
    let id = record.getattr("tool_call_id")?;
    if !id.is_none() {
        wire.set_item("tool_call_id", id)?;
    }
    let continuation = record.getattr("continuation")?;
    if !continuation.is_none() {
        wire.call_method1("update", (reasoning_fields(&continuation)?,))?;
    }
    Ok(wire.into_any().unbind())
}

#[pyfunction]
pub(super) fn messages_payload<'py>(messages: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyTuple>> {
    let encoded = messages
        .try_iter()?
        .map(|message| message?.call_method0("as_wire"))
        .collect::<PyResult<Vec<_>>>()?;
    PyTuple::new(messages.py(), encoded)
}
