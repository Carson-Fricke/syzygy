//! Declare the provider boundary's immutable request and evidence records.

use pyo3::{
    prelude::*,
    types::{PyDict, PyList, PyTuple},
};

use crate::record_method::{RecordCallback, RecordMethod, frozen_record};

use super::{
    binding_dict, invocation_dict, model_completion, model_invocation, role_binding, values,
};

fn declare<'py>(
    module: &Bound<'py, PyModule>,
    name: &str,
    fields: &Bound<'py, PyList>,
    validator: RecordCallback,
    serialize: Option<(&str, &'static std::ffi::CStr, RecordCallback)>,
    property: Option<(&str, &'static std::ffi::CStr, RecordCallback)>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let namespace = PyDict::new(py);
    namespace.set_item(
        "__post_init__",
        Py::new(
            py,
            RecordMethod {
                name: c"__post_init__",
                call: validator,
            },
        )?,
    )?;
    if let Some((name, symbol, call)) = serialize {
        namespace.set_item(name, Py::new(py, RecordMethod { name: symbol, call })?)?;
    }
    if let Some((name, symbol, call)) = property {
        let getter = Py::new(py, RecordMethod { name: symbol, call })?;
        namespace.set_item(
            name,
            py.import("builtins")?
                .getattr("property")?
                .call1((getter,))?,
        )?;
    }
    let class = frozen_record(py, name, fields, &namespace)?;
    module.add(name, &class)?;
    Ok(class)
}

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    let builtins = py.import("builtins")?;
    let typing = py.import("typing")?;
    let text = builtins.getattr("str")?;
    let integer = builtins.getattr("int")?;
    let instant = py.import("datetime")?.getattr("datetime")?;
    let empty = PyTuple::empty(py);
    let literal = typing.getattr("Literal")?;
    let role = literal.get_item(PyTuple::new(py, crate::binding().roles.iter().copied())?)?;
    let options = PyList::empty(py);
    options.append(("max_output_tokens", &integer))?;
    options.append(("allow_tool_calls", builtins.getattr("bool")?, true))?;
    options.append((
        "input_mode",
        literal.get_item(("conversation", "transcript"))?,
        "conversation",
    ))?;
    module.add(
        "CompletionOptions",
        frozen_record(py, "CompletionOptions", &options, &PyDict::new(py))?,
    )?;
    let schema_version = literal.get_item(1)?;
    let optional = typing.getattr("Optional")?;
    let optional_text = optional.get_item(&text)?;
    let mapping = py
        .import("collections.abc")?
        .getattr("Mapping")?
        .get_item((&text, builtins.getattr("object")?))?;
    let optional_mapping = optional.get_item(mapping)?;

    let fields = PyList::new(py, [("id", &text), ("name", &text)])?;
    fields.append(("arguments", &text, ""))?;
    let call = declare(
        module,
        "ToolCall",
        &fields,
        values::tool_call,
        Some(("as_wire", c"as_wire", values::call_wire)),
        None,
    )?;

    let fields = PyList::new(py, [("role", &text), ("content", &text)])?;
    let calls = builtins
        .getattr("tuple")?
        .get_item((call, builtins.getattr("Ellipsis")?))?;
    fields.append(("tool_calls", calls, empty))?;
    fields.append(("tool_call_id", &optional_text, py.None()))?;
    fields.append(("continuation", &optional_mapping, py.None()))?;
    fields.append(("display_reasoning", &optional_text, py.None()))?;
    let message = declare(
        module,
        "ProviderMessage",
        &fields,
        values::message,
        Some(("as_wire", c"as_wire", values::message_wire)),
        Some(("reasoning", c"reasoning", values::readable_reasoning)),
    )?;

    let optional_integer = optional.get_item(&integer)?;
    let fields = PyList::new(
        py,
        [
            ("message", &message),
            ("model", &text),
            ("provider", &text),
            ("role", &role),
            ("prompt_tokens", &optional_integer),
            ("completion_tokens", &optional_integer),
        ],
    )?;
    fields.append(("schema_version", &schema_version, 1))?;
    for field in ["upstream_provider", "generation_id", "finish_reason"] {
        fields.append((field, &optional_text, py.None()))?;
    }
    fields.append(("usage", &optional_mapping, py.None()))?;
    declare(
        module,
        "ModelCompletion",
        &fields,
        model_completion,
        None,
        None,
    )?;

    let fields = PyList::new(
        py,
        [
            ("provider", &text),
            ("model", &text),
            ("version", &text),
            ("role", &role),
            ("request_digest", &text),
            ("response_digest", &text),
            ("created_at", &instant),
        ],
    )?;
    fields.append(("schema_version", &schema_version, 1))?;
    declare(
        module,
        "ProviderInvocation",
        &fields,
        model_invocation,
        Some(("as_dict", c"as_dict", invocation_dict)),
        None,
    )?;

    let fields = PyList::new(
        py,
        [
            ("role", &role),
            ("provider", &text),
            ("profile_id", &text),
            ("model", &text),
            ("assigned_at", &instant),
            ("assignment_digest", &text),
        ],
    )?;
    fields.append(("schema_version", &schema_version, 1))?;
    declare(
        module,
        "RoleBinding",
        &fields,
        role_binding,
        Some(("as_dict", c"as_dict", binding_dict)),
        None,
    )?;
    module.add("Role", role)?;

    crate::port_protocol::register(module, "InvocationLedger", &["record", "list"], &[])?;
    crate::port_protocol::register(module, "ProviderProfileView", &[], &["profile_id"])?;
    crate::port_protocol::register(module, "NativeProvider", &["stream"], &["streaming"])
}
