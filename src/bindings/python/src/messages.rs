//! Immutable session messages, canonical transcript decoding and wire encoding.
//! Each class holds Syzygy's session value; the fields that are Python
//! containers keep the views they were made with.

use std::sync::Arc;

use pyo3::{
    exceptions::{PyTypeError, PyValueError},
    prelude::*,
    types::{PyBool, PyDict, PyInt, PyList, PyString, PyTuple, PyType},
};
use runtime::contracts::{MessageDirection, session};

use crate::{frozen, invalid_input, repr_fields};

mod result;
mod schema;
mod tools;

pub use result::is_mapping;
use result::{json_data, json_value};
pub(crate) use tools::{ToolCorrelation, ToolRequest};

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
