//! Declare structural host ports and keep their static signatures in the stub.

use pyo3::{
    prelude::*,
    types::{PyDict, PyTuple, PyType},
};

use crate::record_method::NativeMethod;

#[pyfunction]
#[pyo3(signature = (*_args, **_kwargs))]
fn protocol_member(_args: &Bound<'_, PyTuple>, _kwargs: Option<&Bound<'_, PyDict>>) {}

pub(crate) fn register(
    module: &Bound<'_, PyModule>,
    name: &str,
    methods: &[&str],
    properties: &[&str],
) -> PyResult<()> {
    register_binding(module, name, methods, properties, &[], false)
}

pub(crate) fn register_binding(
    module: &Bound<'_, PyModule>,
    name: &str,
    methods: &[&str],
    properties: &[&str],
    inherited: &[&str],
    runtime_checkable: bool,
) -> PyResult<()> {
    let py = module.py();
    let namespace = PyDict::new(py);
    namespace.set_item("__module__", crate::binding().module)?;
    let method = wrap_pyfunction!(protocol_member, py)?.into_any();
    for name in methods {
        namespace.set_item(*name, Py::new(py, NativeMethod(method.clone().unbind()))?)?;
    }
    let property = py.import("builtins")?.getattr("property")?;
    for name in properties {
        namespace.set_item(*name, property.call1((&method,))?)?;
    }
    let typing = py.import("typing")?;
    let mut bases = inherited
        .iter()
        .map(|base| module.getattr(*base))
        .collect::<PyResult<Vec<_>>>()?;
    bases.push(typing.getattr("Protocol")?);
    let declared = py
        .get_type::<PyType>()
        .call1((name, PyTuple::new(py, bases)?, namespace))?;
    if runtime_checkable {
        typing.call_method1("runtime_checkable", (&declared,))?;
    }
    module.add(name, declared)
}
