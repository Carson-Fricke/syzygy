//! Optional Python evaluation surface. The native extension owns a single
//! package, including its Python callback contracts and worker supervisor.
mod native;
pub use native::EvaluationEngine;
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyDict, PyList},
};
use runtime::evals::{self, Target};

struct Callbacks<'a, 'py> {
    context: &'a Bound<'py, PyAny>,
    target: Bound<'py, PyAny>,
    record: bool,
}

impl Target for Callbacks<'_, '_> {
    type Fault = PyErr;
    fn start(&mut self) -> PyResult<()> {
        self.target.call_method0("start")?;
        Ok(())
    }
    fn finished(&self) -> PyResult<bool> {
        self.target.call_method0("finished")?.is_truthy()
    }
    fn step(&mut self) -> PyResult<bool> {
        self.context
            .call_method1("step", (&self.target, self.record))?
            .extract()
    }
    fn close(&mut self) -> PyResult<()> {
        self.target.call_method0("close")?;
        Ok(())
    }
}

#[pyfunction]
fn drive<'py>(
    context: &Bound<'py, PyAny>,
    target: &Bound<'py, PyAny>,
    record: bool,
) -> PyResult<bool> {
    evals::drive(&mut Callbacks {
        context,
        target: target.clone(),
        record,
    })
}

#[pyfunction]
fn run_trial<'py>(
    context: &Bound<'py, PyAny>,
    applicable: bool,
    arrange: &Bound<'py, PyAny>,
    snapshot: &Bound<'py, PyAny>,
    score: &Bound<'py, PyAny>,
    cancellation: &Bound<'py, PyAny>,
) -> PyResult<(&'static str, Vec<String>)> {
    let py = context.py();
    let budget = context.getattr("budget")?;
    let report = evals::run_trial(
        applicable,
        || {
            Ok(Callbacks {
                context,
                target: arrange.call0()?,
                record: true,
            })
        },
        || budget.call_method0("check").map(drop),
        || {
            budget
                .getattr("reason")
                .and_then(|r| r.is_truthy())
                .unwrap_or(false)
        },
        |t| snapshot.call1((&t.target,)).map(drop),
        |_, _| score.call0().map(drop),
    );
    let mut faults = Vec::new();
    for (stage, err) in report.faults {
        if !err.is_instance_of::<pyo3::exceptions::PyException>(py)
            && !err.matches(py, cancellation)?
        {
            return Err(err);
        }
        let name = if stage.is_empty() {
            err.get_type(py).name()?.to_string()
        } else {
            stage.to_owned()
        };
        faults.push(format!("{name}: {}", err.value(py)));
    }
    Ok((report.status.name(), faults))
}

#[pyfunction]
fn trial_passed(status: &str, checks: Vec<bool>, exercised: bool) -> bool {
    evals::trial_passed(status, checks, exercised)
}

#[pyfunction]
fn plan(
    py: Python<'_>,
    cases: Vec<String>,
    variants: Vec<String>,
    seed: u64,
    repeat: u32,
) -> PyResult<Bound<'_, PyList>> {
    let rows = evals::plan(&cases, &variants, seed, repeat).map_err(PyValueError::new_err)?;
    PyList::new(
        py,
        rows.into_iter()
            .map(|t| (t.case, t.variant, t.seed, t.replica)),
    )
}

#[pyfunction]
fn compare(py: Python<'_>, outcomes: &str, plan: &str) -> PyResult<String> {
    py.detach(|| {
        let rows: Vec<evals::Outcome> =
            serde_json::from_str(outcomes).map_err(|e| PyValueError::new_err(e.to_string()))?;
        let spec = serde_json::from_str(plan).map_err(|e| PyValueError::new_err(e.to_string()))?;
        let pairs = evals::compare(&rows, &spec).map_err(PyValueError::new_err)?;
        serde_json::to_string(&pairs).map_err(|e| PyValueError::new_err(e.to_string()))
    })
}

/// Load the bundled, build-time trusted Python modules in dependency order.
/// Their qualified names belong to the embedding extension, just like its classes.
pub fn register(parent: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = parent.py();
    let modules = py.import("sys")?.getattr("modules")?;
    let name = format!("{}.evals", parent.name()?);
    let api = PyModule::new(py, &name)?;
    api.add("__path__", PyList::empty(py))?;
    api.add("__package__", &name)?;
    modules.set_item(&name, &api)?;
    api.add_function(wrap_pyfunction!(drive, &api)?)?;
    api.add_function(wrap_pyfunction!(run_trial, &api)?)?;
    api.add_function(wrap_pyfunction!(trial_passed, &api)?)?;
    api.add_function(wrap_pyfunction!(plan, &api)?)?;
    api.add_function(wrap_pyfunction!(compare, &api)?)?;
    native::register(&api)?;
    let builtin = py.import("builtins")?;
    for (key, code) in [
        ("contracts", include_str!("../evals/contracts.py")),
        ("evidence", include_str!("../evals/evidence.py")),
        ("bindings", include_str!("../evals/bindings.py")),
        ("observer", include_str!("../evals/observer.py")),
        ("runner", include_str!("../evals/runner.py")),
        ("checkpoint", include_str!("../evals/checkpoint.py")),
        ("workers", include_str!("../evals/workers.py")),
        ("study", include_str!("../evals/study.py")),
        ("", include_str!("../evals/__init__.py")),
    ] {
        let module = if key.is_empty() {
            api.clone()
        } else {
            let qualified = format!("{name}.{key}");
            let module = PyModule::new(py, &qualified)?;
            modules.set_item(&qualified, &module)?;
            module.add("__package__", &name)?;
            api.add(key, &module)?;
            module
        };
        let filename = format!("<syzygy/evals/{key}.py>");
        let compiled = builtin.call_method1("compile", (code, filename, "exec"))?;
        let globals: Bound<'_, PyDict> = module.dict();
        builtin.call_method1("exec", (compiled, globals))?;
    }
    parent.add("evals", api)
}
