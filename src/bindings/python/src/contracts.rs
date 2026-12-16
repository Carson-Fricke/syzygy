//! Bind neutral runtime values for callers in the Python application.

use pyo3::{exceptions::PyValueError, prelude::*, types::PyString};
use runtime::contracts::{OutputChannel, OutputDelta};

#[pyclass(name = "OutputDelta", module = "syzygy", frozen, eq, hash)]
#[derive(Eq, Hash, PartialEq)]
pub struct PyOutputDelta(pub OutputDelta);

#[pymethods]
impl PyOutputDelta {
    #[new]
    fn new(channel: &Bound<'_, PyAny>, text: &Bound<'_, PyAny>) -> PyResult<Self> {
        let invalid = || PyValueError::new_err("output delta requires a known channel and text");
        let channel = channel.cast::<PyString>().map_err(|_| invalid())?;
        let channel = OutputChannel::from_name(channel.to_str()?).ok_or_else(invalid)?;
        let text = text.cast::<PyString>().map_err(|_| invalid())?.to_str()?;
        Ok(Self(OutputDelta {
            channel,
            text: text.to_owned(),
        }))
    }

    #[getter]
    fn channel(&self) -> &'static str {
        self.0.channel.as_str()
    }

    #[getter]
    fn text(&self) -> &str {
        &self.0.text
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        let channel = PyString::new(py, self.channel()).repr()?;
        let text = PyString::new(py, self.text()).repr()?;
        Ok(format!(
            "OutputDelta(channel={}, text={})",
            channel.to_str()?,
            text.to_str()?
        ))
    }
}
