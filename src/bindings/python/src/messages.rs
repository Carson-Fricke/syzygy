//! Immutable session messages, canonical transcript decoding and wire encoding.
//! Each class holds Syzygy's session value; the fields that are Python
//! containers keep the views they were made with.

use std::sync::Arc;

use pyo3::{
    exceptions::{PyRecursionError, PyTypeError, PyValueError},
    prelude::*,
    sync::PyOnceLock,
    types::{PyBool, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple, PyType},
};
use runtime::contracts::{MessageDirection, session};
use serde_json::{Map, Number, Value};

use crate::{frozen, invalid_input, repr_fields};

mod schema;

fn field_text(value: &Bound<'_, PyAny>, error: &str) -> PyResult<String> {
    Ok(value
        .cast::<PyString>()
        .map_err(|_| invalid_input(error))?
        .to_str()?
        .to_owned())
}

fn nonblank(value: &Bound<'_, PyAny>, field: &str) -> PyResult<String> {
    let value = field_text(value, &format!("{field} must be non-empty text"))?;
    session::nonblank(value, field).map_err(invalid_input)
}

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

fn json_value<'py>(value: &Bound<'py, PyAny>, immutable: bool) -> PyResult<Bound<'py, PyAny>> {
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
fn json_data(view: &Bound<'_, PyAny>) -> PyResult<Map<String, Value>> {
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

/// One model-requested operation, without a provider wire representation.
#[pyclass(name = "ToolRequest", module = "syzygy", frozen)]
pub(crate) struct ToolRequest(pub(crate) session::ToolRequest);

#[pymethods]
impl ToolRequest {
    #[new]
    #[pyo3(signature = (id, name, arguments = DefaultArgument::Missing))]
    fn new(
        id: &Bound<'_, PyAny>,
        name: &Bound<'_, PyAny>,
        arguments: DefaultArgument<'_>,
    ) -> PyResult<Self> {
        let id = nonblank(id, "request id")?;
        let name = nonblank(name, "request name")?;
        let arguments = match arguments {
            DefaultArgument::Missing => String::new(),
            DefaultArgument::Given(arguments) => {
                field_text(&arguments, "request arguments must be text")?
            }
        };
        session::ToolRequest::new(id, name, arguments)
            .map(Self)
            .map_err(invalid_input)
    }

    #[classmethod]
    fn from_provider(_cls: &Bound<'_, PyType>, request: &Bound<'_, PyAny>) -> PyResult<Self> {
        Self::new(
            &request.getattr("id")?,
            &request.getattr("name")?,
            DefaultArgument::Given(request.getattr("arguments")?),
        )
    }

    #[getter]
    fn id(&self) -> &str {
        self.0.id()
    }

    #[getter]
    fn name(&self) -> &str {
        self.0.name()
    }

    #[getter]
    fn arguments(&self) -> &str {
        self.0.arguments()
    }

    fn as_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let value = PyDict::new(py);
        value.set_item("id", self.0.id())?;
        value.set_item("name", self.0.name())?;
        value.set_item("arguments", self.0.arguments())?;
        Ok(value)
    }

    #[classmethod]
    fn __get_pydantic_core_schema__<'py>(
        cls: &Bound<'py, PyType>,
        _source: &Bound<'py, PyAny>,
        handler: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        schema::core_schema(cls, handler)
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        repr_fields("ToolRequest", &self.as_dict(py)?)
    }

    fn __setattr__(&self, name: &str, _value: &Bound<'_, PyAny>, py: Python<'_>) -> PyResult<()> {
        frozen(py, name, "assign to")
    }

    fn __delattr__(&self, name: &str, py: Python<'_>) -> PyResult<()> {
        frozen(py, name, "delete")
    }

    fn __eq__(&self, other: &Self) -> bool {
        self.0 == other.0
    }

    fn __hash__(&self, py: Python<'_>) -> PyResult<isize> {
        (self.0.id(), self.0.name(), self.0.arguments())
            .into_pyobject(py)?
            .hash()
    }
}

pub(crate) enum DefaultArgument<'py> {
    Missing,
    Given(Bound<'py, PyAny>),
}

impl<'py> FromPyObject<'_, 'py> for DefaultArgument<'py> {
    type Error = std::convert::Infallible;

    fn extract(value: Borrowed<'_, 'py, PyAny>) -> Result<Self, Self::Error> {
        Ok(Self::Given(value.to_owned()))
    }
}

/// The immutable, exact join to a request in a particular message.
#[pyclass(module = "syzygy", frozen)]
pub(crate) struct ToolCorrelation(pub(crate) runtime::contracts::ToolCorrelation);

#[pymethods]
impl ToolCorrelation {
    #[new]
    fn new(
        request_message_id: &Bound<'_, PyAny>,
        request_id: &Bound<'_, PyAny>,
        tool_name: &Bound<'_, PyAny>,
    ) -> PyResult<Self> {
        let request_message_id = nonblank(request_message_id, "request message id")?;
        let request_id = nonblank(request_id, "request id")?;
        let tool_name = nonblank(tool_name, "tool name")?;
        session::correlation(request_message_id, request_id, tool_name)
            .map(Self)
            .map_err(invalid_input)
    }

    #[getter]
    fn request_message_id(&self) -> &str {
        &self.0.request_message_id
    }

    #[getter]
    fn request_id(&self) -> &str {
        &self.0.request_id
    }

    #[getter]
    fn tool_name(&self) -> &str {
        &self.0.tool_name
    }

    pub(crate) fn as_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let value = PyDict::new(py);
        value.set_item("request_message_id", &self.0.request_message_id)?;
        value.set_item("request_id", &self.0.request_id)?;
        value.set_item("tool_name", &self.0.tool_name)?;
        Ok(value)
    }

    #[classmethod]
    fn __get_pydantic_core_schema__<'py>(
        cls: &Bound<'py, PyType>,
        _source: &Bound<'py, PyAny>,
        handler: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        schema::core_schema(cls, handler)
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        repr_fields("ToolCorrelation", &self.as_dict(py)?)
    }

    fn __setattr__(&self, name: &str, _value: &Bound<'_, PyAny>, py: Python<'_>) -> PyResult<()> {
        frozen(py, name, "assign to")
    }

    fn __delattr__(&self, name: &str, py: Python<'_>) -> PyResult<()> {
        frozen(py, name, "delete")
    }

    fn __eq__(&self, other: &Self) -> bool {
        self.0 == other.0
    }

    fn __hash__(&self, py: Python<'_>) -> PyResult<isize> {
        let link = &self.0;
        (&link.request_message_id, &link.request_id, &link.tool_name)
            .into_pyobject(py)?
            .hash()
    }
}

/// Uniform content for operator input, deliveries, prompts, and results.
#[pyclass(module = "syzygy", frozen)]
pub(crate) struct MessageContent {
    pub(crate) value: Arc<session::MessageContent>,
    pub(crate) correlation: Option<Py<ToolCorrelation>>,
    /// The result as an immutable mapping of tuples and mappings.
    pub(crate) result: Option<Py<PyAny>>,
    pub(crate) requests: Py<PyTuple>,
}

#[pymethods]
impl MessageContent {
    #[new]
    #[pyo3(signature = (text, source, correlation = None, result = None, requests = DefaultArgument::Missing))]
    fn new(
        text: &Bound<'_, PyAny>,
        source: &Bound<'_, PyAny>,
        correlation: Option<&Bound<'_, PyAny>>,
        result: Option<&Bound<'_, PyAny>>,
        requests: DefaultArgument<'_>,
    ) -> PyResult<Self> {
        let py = text.py();
        let text = field_text(text, "content text must be text")?;
        let source = nonblank(source, "content source")?;
        let correlation = correlation
            .map(|value| {
                value
                    .cast::<ToolCorrelation>()
                    .cloned()
                    .map_err(|_| invalid_input("correlation must be a ToolCorrelation"))
            })
            .transpose()?;
        let result = result
            .map(|value| {
                if !is_mapping(value)? {
                    return Err(invalid_input("result must be a mapping"));
                }
                json_value(value, true)
            })
            .transpose()?;
        let requests = match requests {
            DefaultArgument::Missing => PyTuple::empty(py),
            DefaultArgument::Given(requests) => py
                .get_type::<PyTuple>()
                .call1((requests,))?
                .cast_into::<PyTuple>()?,
        };
        let operations = requests
            .iter()
            .map(|request| {
                request
                    .cast::<ToolRequest>()
                    .map(|request| request.get().0.clone())
                    .map_err(|_| invalid_input("requests must contain ToolRequest values"))
            })
            .collect::<PyResult<Vec<_>>>()?;
        let value = session::MessageContent::new(
            text,
            source,
            correlation.as_ref().map(|link| link.get().0.clone()),
            result.as_ref().map(json_data).transpose()?,
            operations,
        )
        .map_err(invalid_input)?;
        Ok(Self {
            value: Arc::new(value),
            correlation: correlation.map(Bound::unbind),
            result: result.map(Bound::unbind),
            requests: requests.unbind(),
        })
    }

    #[getter]
    fn text(&self) -> &str {
        self.value.text()
    }

    #[getter]
    fn source(&self) -> &str {
        self.value.source()
    }

    #[getter]
    fn correlation(&self, py: Python<'_>) -> Option<Py<ToolCorrelation>> {
        self.correlation.as_ref().map(|link| link.clone_ref(py))
    }

    #[getter]
    fn result(&self, py: Python<'_>) -> Option<Py<PyAny>> {
        self.result.as_ref().map(|result| result.clone_ref(py))
    }

    #[getter]
    fn requests(&self, py: Python<'_>) -> Py<PyTuple> {
        self.requests.clone_ref(py)
    }

    pub(crate) fn as_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let value = self.content_fields(py)?;
        let requests = self
            .value
            .requests()
            .iter()
            .map(|request| ToolRequest(request.clone()).as_dict(py))
            .collect::<PyResult<Vec<_>>>()?;
        value.set_item("requests", PyList::new(py, requests)?)?;
        Ok(value)
    }

    pub(crate) fn as_content<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let kwargs = PyDict::new(py);
        kwargs.set_item("ensure_ascii", true)?;
        kwargs.set_item("sort_keys", true)?;
        kwargs.set_item("separators", (",", ":"))?;
        kwargs.set_item("allow_nan", false)?;
        py.import("json")?
            .getattr("dumps")?
            .call((self.content_fields(py)?,), Some(&kwargs))
    }

    #[classmethod]
    fn __get_pydantic_core_schema__<'py>(
        cls: &Bound<'py, PyType>,
        _source: &Bound<'py, PyAny>,
        handler: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        schema::core_schema(cls, handler)
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        let value = PyDict::new(py);
        value.set_item("text", self.value.text())?;
        value.set_item("source", self.value.source())?;
        value.set_item("correlation", self.correlation.as_ref().map(|v| v.bind(py)))?;
        value.set_item("result", self.result.as_ref().map(|v| v.bind(py)))?;
        value.set_item("requests", self.requests.bind(py))?;
        repr_fields("MessageContent", &value)
    }

    fn __setattr__(&self, name: &str, _value: &Bound<'_, PyAny>, py: Python<'_>) -> PyResult<()> {
        frozen(py, name, "assign to")
    }

    fn __delattr__(&self, name: &str, py: Python<'_>) -> PyResult<()> {
        frozen(py, name, "delete")
    }

    fn __eq__(&self, other: &Self, py: Python<'_>) -> PyResult<bool> {
        self.as_dict(py)?.eq(other.as_dict(py)?)
    }

    fn __hash__(&self, py: Python<'_>) -> PyResult<isize> {
        if self.result.is_some() {
            return Err(PyTypeError::new_err("unhashable type: 'mappingproxy'"));
        }
        (
            self.value.text(),
            self.value.source(),
            self.correlation.as_ref().map(|v| v.bind(py)),
            py.None(),
            self.requests.bind(py),
        )
            .into_pyobject(py)?
            .hash()
    }
}

impl MessageContent {
    fn content_fields<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let value = PyDict::new(py);
        value.set_item("text", self.value.text())?;
        value.set_item("source", self.value.source())?;
        let correlation = self
            .value
            .correlation()
            .map(|link| ToolCorrelation(link.clone()).as_dict(py))
            .transpose()?;
        value.set_item("correlation", correlation)?;
        let result = self
            .result
            .as_ref()
            .map(|result| json_value(result.bind(py), false))
            .transpose()?;
        value.set_item("result", result)?;
        Ok(value)
    }
}

/// An immutable message in the caller-supplied session scope and order.
#[pyclass(module = "syzygy", frozen)]
pub struct SessionMessage {
    pub value: session::SessionMessage,
    /// The content object the message was made with; it holds the same value.
    pub(crate) content: Py<MessageContent>,
}

fn checked_position(value: &Bound<'_, PyAny>) -> PyResult<u64> {
    let error = || invalid_input("position must be a non-negative integer");
    if value.is_instance_of::<PyBool>() || !value.is_instance_of::<PyInt>() || value.lt(0)? {
        return Err(error());
    }
    value.extract().map_err(|_| error())
}

#[pymethods]
impl SessionMessage {
    #[new]
    #[pyo3(signature = (message_id, direction, content, position = DefaultArgument::Missing))]
    fn new(
        message_id: &Bound<'_, PyAny>,
        direction: &Bound<'_, PyAny>,
        content: &Bound<'_, PyAny>,
        position: DefaultArgument<'_>,
    ) -> PyResult<Self> {
        let message_id = nonblank(message_id, "message id")?;
        let direction = field_text(direction, "unsupported session direction")?;
        let direction = MessageDirection::from_name(&direction).map_err(invalid_input)?;
        let content = content
            .cast::<MessageContent>()
            .map_err(|_| invalid_input("content must be MessageContent"))?;
        let position = match position {
            DefaultArgument::Missing => 0,
            DefaultArgument::Given(value) => checked_position(&value)?,
        };
        let value = session::SessionMessage::new(
            message_id,
            direction,
            Arc::clone(&content.get().value),
            position,
        )
        .map_err(invalid_input)?;
        Ok(Self {
            value,
            content: content.clone().unbind(),
        })
    }

    #[getter]
    fn message_id(&self) -> &str {
        self.value.message_id()
    }

    #[getter]
    fn direction(&self) -> &'static str {
        self.value.direction().as_str()
    }

    #[getter]
    fn content(&self, py: Python<'_>) -> Py<MessageContent> {
        self.content.clone_ref(py)
    }

    #[getter]
    fn position(&self) -> u64 {
        self.value.position()
    }

    pub(crate) fn as_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let value = PyDict::new(py);
        value.set_item("message_id", self.value.message_id())?;
        value.set_item("direction", self.direction())?;
        value.set_item("content", self.content.bind(py).get().as_dict(py)?)?;
        value.set_item("position", self.value.position())?;
        Ok(value)
    }

    #[classmethod]
    fn from_dict<'py>(
        _cls: &Bound<'py, PyType>,
        value: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, Self>> {
        schema::decode(value)
    }

    #[classmethod]
    fn __get_pydantic_core_schema__<'py>(
        cls: &Bound<'py, PyType>,
        _source: &Bound<'py, PyAny>,
        handler: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        schema::core_schema(cls, handler)
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        let value = PyDict::new(py);
        value.set_item("message_id", self.value.message_id())?;
        value.set_item("direction", self.direction())?;
        value.set_item("content", self.content.bind(py))?;
        value.set_item("position", self.value.position())?;
        repr_fields("SessionMessage", &value)
    }

    fn __setattr__(&self, name: &str, _value: &Bound<'_, PyAny>, py: Python<'_>) -> PyResult<()> {
        frozen(py, name, "assign to")
    }

    fn __delattr__(&self, name: &str, py: Python<'_>) -> PyResult<()> {
        frozen(py, name, "delete")
    }

    fn __eq__(&self, other: &Self, py: Python<'_>) -> PyResult<bool> {
        self.as_dict(py)?.eq(other.as_dict(py)?)
    }

    fn __hash__(&self, py: Python<'_>) -> PyResult<isize> {
        (
            self.value.message_id(),
            self.direction(),
            self.content.bind(py),
            self.value.position(),
        )
            .into_pyobject(py)?
            .hash()
    }
}

impl SessionMessage {
    /// The Python value of a message the engine holds.
    pub fn wrap(py: Python<'_>, value: session::SessionMessage) -> PyResult<Self> {
        let content = value.content();
        let correlation = content
            .correlation()
            .map(|link| Py::new(py, ToolCorrelation(link.clone())))
            .transpose()?;
        let result = content
            .result()
            .map(|result| {
                let plain = crate::json_codec::object(py, result)?;
                json_value(plain.as_any(), true).map(Bound::unbind)
            })
            .transpose()?;
        let requests = content
            .requests()
            .iter()
            .map(|request| Py::new(py, ToolRequest(request.clone())))
            .collect::<PyResult<Vec<_>>>()?;
        let wrapped = MessageContent {
            value: Arc::clone(value.content()),
            correlation,
            result,
            requests: PyTuple::new(py, requests)?.unbind(),
        };
        Ok(Self {
            value,
            content: Py::new(py, wrapped)?,
        })
    }
}

#[allow(dead_code)]
pub(crate) fn load_canonical<'py>(
    data: &Bound<'py, PyAny>,
    expected: MessageDirection,
    error: &'static str,
) -> PyResult<Option<Bound<'py, SessionMessage>>> {
    if !data.contains("sessionMessage")? {
        return Ok(None);
    }
    let input = data.get_item("sessionMessage")?;
    if !is_mapping(&input)? {
        return Err(PyValueError::new_err("sessionMessage must be a mapping"));
    }
    let message = schema::decode(&input)?;
    if message.get().value.direction() != expected {
        return Err(PyValueError::new_err(error));
    }
    Ok(Some(message))
}

fn canonical_value<'py>(record: &Bound<'py, PyAny>) -> PyResult<Option<Bound<'py, PyAny>>> {
    let data = record.getattr("data")?;
    if !data.is_truthy()? {
        return Ok(None);
    }
    let value = data.call_method1("get", ("sessionMessage",))?;
    if is_mapping(&value)? {
        Ok(Some(value))
    } else {
        Ok(None)
    }
}

fn decode_record(record: &Bound<'_, PyAny>, value: &Bound<'_, PyAny>) -> PyResult<SessionMessage> {
    let py = record.py();
    let decoded = schema::decode(value)?;
    let message = decoded.get();
    if !record
        .getattr("message_id")?
        .eq(message.value.message_id())?
    {
        return Err(invalid_input(
            "sessionMessage identity differs from durable record",
        ));
    }
    let position = checked_position(&record.getattr("input_position")?)?;
    Ok(SessionMessage {
        value: message.value.at(position),
        content: message.content.clone_ref(py),
    })
}

#[pyfunction]
pub(crate) fn from_record(record: &Bound<'_, PyAny>) -> PyResult<SessionMessage> {
    let value = canonical_value(record)?
        .ok_or_else(|| PyValueError::new_err("durable record has no canonical sessionMessage"))?;
    decode_record(record, &value)
}

#[pyfunction]
fn decode_transcript<'py>(records: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyTuple>> {
    let py = records.py();
    let mut messages = Vec::new();
    for record in records.try_iter()? {
        let record = record?;
        if let Some(value) = canonical_value(&record)? {
            messages.push(Py::new(py, decode_record(&record, &value)?)?);
        }
    }
    PyTuple::new(py, messages)
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<ToolRequest>()?;
    module.add_class::<ToolCorrelation>()?;
    module.add_class::<MessageContent>()?;
    module.add_class::<SessionMessage>()?;
    schema::register(module)?;
    module.add_function(wrap_pyfunction!(from_record, module)?)?;
    module.add_function(wrap_pyfunction!(decode_transcript, module)?)
}
