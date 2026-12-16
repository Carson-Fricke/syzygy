//! Derive the Python boundary schema and dataclass reflection from the native message fields.

use pyo3::{
    prelude::*,
    sync::PyOnceLock,
    types::{PyDict, PyList, PyString, PyTuple, PyType},
};
use runtime::contracts::MessageDirection;

use super::{DefaultArgument, MessageContent, SessionMessage, ToolCorrelation, ToolRequest};

static ADAPTER: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
const WIRE_TYPE: &str = "_wire_type";

pub(super) fn core_schema<'py>(
    cls: &Bound<'py, PyType>,
    handler: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    handler.call_method1("generate_schema", (cls.getattr(WIRE_TYPE)?,))
}

pub(super) fn decode<'py>(value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, SessionMessage>> {
    let py = value.py();
    let adapter = ADAPTER.get(py).expect("native session adapter registered");
    Ok(adapter
        .bind(py)
        .call_method1("validate_python", (value,))?
        .cast_into::<SessionMessage>()?)
}

#[pyfunction]
fn tool_request<'py>(
    input: Bound<'py, PyAny>,
    handler: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = input.py();
    if input.is_instance_of::<ToolRequest>() {
        return Ok(input);
    }
    let parsed = handler.call1((input,))?;
    let value = ToolRequest::new(
        &parsed.getattr("id")?,
        &parsed.getattr("name")?,
        DefaultArgument::Given(parsed.getattr("arguments")?),
    )?;
    Ok(Py::new(py, value)?.into_bound(py).into_any())
}

#[pyfunction]
fn tool_correlation<'py>(
    input: Bound<'py, PyAny>,
    handler: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = input.py();
    if input.is_instance_of::<ToolCorrelation>() {
        return Ok(input);
    }
    let parsed = handler.call1((input,))?;
    let value = ToolCorrelation::new(
        &parsed.getattr("request_message_id")?,
        &parsed.getattr("request_id")?,
        &parsed.getattr("tool_name")?,
    )?;
    Ok(Py::new(py, value)?.into_bound(py).into_any())
}

#[pyfunction]
fn message_content<'py>(
    input: Bound<'py, PyAny>,
    handler: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = input.py();
    if input.is_instance_of::<MessageContent>() {
        return Ok(input);
    }
    let parsed = handler.call1((input,))?;
    let correlation = parsed.getattr("correlation")?;
    let result = parsed.getattr("result")?;
    let value = MessageContent::new(
        &parsed.getattr("text")?,
        &parsed.getattr("source")?,
        (!correlation.is_none()).then_some(&correlation),
        (!result.is_none()).then_some(&result),
        DefaultArgument::Given(parsed.getattr("requests")?),
    )?;
    Ok(Py::new(py, value)?.into_bound(py).into_any())
}

#[pyfunction]
fn session_message<'py>(
    input: Bound<'py, PyAny>,
    handler: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = input.py();
    if input.is_instance_of::<SessionMessage>() {
        return Ok(input);
    }
    let parsed = handler.call1((input,))?;
    let value = SessionMessage::new(
        &parsed.getattr("message_id")?,
        &parsed.getattr("direction")?,
        &parsed.getattr("content")?,
        DefaultArgument::Given(parsed.getattr("position")?),
    )?;
    Ok(Py::new(py, value)?.into_bound(py).into_any())
}

#[pyfunction]
fn serialize_message<'py>(
    template: &Bound<'py, PyAny>,
    input: &Bound<'py, PyAny>,
    handler: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let fields = PyDict::new(input.py());
    for name in template.getattr("__match_args__")?.try_iter()? {
        let name = name?.cast_into::<PyString>()?;
        let value = input.getattr(&name)?;
        fields.set_item(name, value)?;
    }
    let view = template.call((), Some(&fields))?;
    handler.call1((view,))
}

type Field<'a, 'py> = (
    &'static str,
    &'a Bound<'py, PyAny>,
    Option<Bound<'py, PyAny>>,
);

fn nullable<'py>(ty: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    ty.call_method1("__or__", (ty.py().None().into_bound(ty.py()).get_type(),))
}

fn wire_type<'py>(
    native: &Bound<'py, PyType>,
    fields: &[Field<'_, 'py>],
    wrapper: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = native.py();
    let name = native.getattr("__name__")?;
    let namespace = PyDict::new(py);
    namespace.set_item("__doc__", native.getattr("__doc__")?)?;
    namespace.set_item("__module__", native.getattr("__module__")?)?;
    let config = PyDict::new(py);
    config.set_item("extra", "forbid")?;
    namespace.set_item("__pydantic_config__", &config)?;
    let options = PyDict::new(py);
    options.set_item("namespace", namespace)?;
    options.set_item("frozen", true)?;
    options.set_item("slots", true)?;
    let definitions = PyList::empty(py);
    for (name, annotation, default) in fields {
        match default {
            Some(value) => definitions.append((name, annotation, value))?,
            None => definitions.append((name, annotation))?,
        }
    }
    let template = py.import("dataclasses")?.call_method(
        "make_dataclass",
        (name, definitions),
        Some(&options),
    )?;
    for property in [
        "__dataclass_fields__",
        "__dataclass_params__",
        "__annotations__",
        "__match_args__",
    ] {
        native.setattr(property, template.getattr(property)?)?;
    }
    native.setattr("__pydantic_config__", config)?;
    let pydantic = py.import("pydantic")?;
    let validator = pydantic.getattr("WrapValidator")?.call1((wrapper,))?;
    let serialize = py
        .import("functools")?
        .getattr("partial")?
        .call1((wrap_pyfunction!(serialize_message, py)?, &template))?;
    let serializer = pydantic.getattr("WrapSerializer")?.call1((serialize,))?;
    let annotated = py
        .import("typing")?
        .getattr("Annotated")?
        .get_item((template, validator, serializer))?;
    native.setattr(WIRE_TYPE, &annotated)?;
    Ok(annotated)
}

fn adapter(module: &Bound<'_, PyModule>) -> PyResult<Py<PyAny>> {
    let py = module.py();
    let builtins = py.import("builtins")?;
    let str_type = builtins.getattr("str")?;
    let direction = py.import("typing")?.getattr("Literal")?.get_item((
        MessageDirection::Incoming.as_str(),
        MessageDirection::Outgoing.as_str(),
        MessageDirection::Instruction.as_str(),
    ))?;
    let request = wire_type(
        &py.get_type::<ToolRequest>(),
        &[
            ("id", &str_type, None),
            ("name", &str_type, None),
            (
                "arguments",
                &str_type,
                Some("".into_pyobject(py)?.into_any()),
            ),
        ],
        wrap_pyfunction!(tool_request, module)?.into_any(),
    )?;
    let correlation = wire_type(
        &py.get_type::<ToolCorrelation>(),
        &[
            ("request_message_id", &str_type, None),
            ("request_id", &str_type, None),
            ("tool_name", &str_type, None),
        ],
        wrap_pyfunction!(tool_correlation, module)?.into_any(),
    )?;
    let map = py
        .import("collections.abc")?
        .getattr("Mapping")?
        .get_item((&str_type, builtins.getattr("object")?))?;
    let requests = builtins
        .getattr("tuple")?
        .get_item((&request, builtins.getattr("Ellipsis")?))?;
    let content = wire_type(
        &py.get_type::<MessageContent>(),
        &[
            ("text", &str_type, None),
            ("source", &str_type, None),
            (
                "correlation",
                &nullable(&correlation)?,
                Some(py.None().into_bound(py)),
            ),
            ("result", &nullable(&map)?, Some(py.None().into_bound(py))),
            ("requests", &requests, Some(PyTuple::empty(py).into_any())),
        ],
        wrap_pyfunction!(message_content, module)?.into_any(),
    )?;
    let message = wire_type(
        &py.get_type::<SessionMessage>(),
        &[
            ("message_id", &str_type, None),
            ("direction", &direction, None),
            ("content", &content, None),
            (
                "position",
                &builtins.getattr("int")?,
                Some(0_i64.into_pyobject(py)?.into_any()),
            ),
        ],
        wrap_pyfunction!(session_message, module)?.into_any(),
    )?;
    Ok(py
        .import("pydantic")?
        .getattr("TypeAdapter")?
        .call1((message,))?
        .unbind())
}

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let adapter = ADAPTER.get_or_try_init(module.py(), || adapter(module))?;
    module.add("SESSION_MESSAGE_ADAPTER", adapter.bind(module.py()))
}
