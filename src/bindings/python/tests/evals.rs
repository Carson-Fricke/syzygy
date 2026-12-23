#![cfg(feature = "evals")]
use pyo3::{prelude::*, types::PyModule};

#[test]
fn independent_host() {
    Python::initialize();
    Python::attach(|py| {
        let host = PyModule::new(py, "fixture")?;
        py.import("sys")?
            .getattr("modules")?
            .set_item("fixture", &host)?;
        syzygy_python::evals::register(&host)?;
        let tests = std::ffi::CString::new(include_str!("study.py")).unwrap();
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/study.py");
        host.add("__file__", file.to_str().unwrap())?;
        let code = py
            .import("builtins")?
            .call_method1("compile", (tests.to_str().unwrap(), file, "exec"))?;
        py.import("builtins")?
            .call_method1("exec", (code, host.dict()))?;
        Ok::<_, PyErr>(())
    })
    .inspect_err(|e| Python::attach(|py| e.print(py)))
    .unwrap();
}
