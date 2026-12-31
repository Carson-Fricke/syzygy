//! Immutable Python wrappers for tool requests and their correlation keys.
use super::{DefaultArgument, field_text, nonblank, schema};
use crate::{frozen, invalid_input, repr_fields};
use pyo3::{
    prelude::*,
    types::{PyDict, PyType},
};
use runtime::contracts::session;

/// One model-requested operation, without a provider wire representation.
#[pyclass(name = "ToolRequest", module = "syzygy", frozen)]
pub(crate) struct ToolRequest(pub(crate) session::ToolRequest);

#[pymethods]
impl ToolRequest {
    #[new]
    #[pyo3(signature = (id, name, arguments = DefaultArgument::Missing))]
    pub(super) fn new(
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

    pub(super) fn as_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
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

/// The immutable, exact join to a request in a particular message.
#[pyclass(module = "syzygy", frozen)]
pub(crate) struct ToolCorrelation(pub(crate) runtime::contracts::ToolCorrelation);

#[pymethods]
impl ToolCorrelation {
    #[new]
    pub(super) fn new(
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
