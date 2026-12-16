//! Pure model-family request presentation and call decoding.

use pyo3::{
    prelude::*,
    types::{PyDict, PyString, PyTuple},
};

use crate::copy_payload;

fn tuple<'py>(sequence: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyTuple>> {
    Ok(sequence
        .py()
        .get_type::<PyTuple>()
        .call1((sequence,))?
        .cast_into()?)
}

#[pyclass(module = "syzygy", subclass)]
struct NativeToolsAdapter;

#[pymethods]
impl NativeToolsAdapter {
    #[new]
    fn new() -> Self {
        Self
    }

    #[classattr]
    fn family() -> &'static str {
        "generic"
    }

    #[classattr]
    fn version() -> &'static str {
        "1"
    }

    fn prepare_messages<'py>(&self, messages: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyTuple>> {
        tuple(messages)
    }

    fn prepare_tools<'py>(&self, tools: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyTuple>> {
        let py = tools.py();
        let mut prepared = Vec::new();
        for tool in tools.try_iter()? {
            prepared.push(copy_payload(py, Some(&tool?))?);
        }
        PyTuple::new(py, prepared)
    }

    fn decode_calls<'py>(&self, calls: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyTuple>> {
        tuple(calls)
    }
}

/// The adapter for a model's family. Syzygy's provider adapters apply the
/// request changes a family needs, so every family presents generically.
#[pyfunction]
fn model_family_adapter<'py>(model: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    model.py().get_type::<NativeToolsAdapter>().call0()
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<NativeToolsAdapter>()?;
    crate::port_protocol::register(
        module,
        "ModelFamilyAdapter",
        &["prepare_messages", "prepare_tools", "decode_calls"],
        &[],
    )?;
    // The structural port exposes names selected by composition.
    let protocol = module.getattr("ModelFamilyAdapter")?;
    let fields = PyDict::new(module.py());
    for name in ["family", "version"] {
        fields.set_item(name, module.py().get_type::<PyString>())?;
    }
    protocol.setattr("__annotations__", fields)?;
    module.add_function(wrap_pyfunction!(model_family_adapter, module)?)
}
