use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
    types::{PyBytes, PyList},
};
use runtime::{
    engine::{DurableCheckpoint, Engine},
    evals,
};
use std::{collections::BTreeMap, fs::File, path::PathBuf, process::Command, time::Duration};

fn invalid(err: impl ToString) -> PyErr {
    PyValueError::new_err(err.to_string())
}

/// An embedding host lends its existing core, with the same log and services.
#[pyclass(frozen)]
pub struct EvaluationEngine(pub Engine);

#[pymethods]
impl EvaluationEngine {
    fn before_phase(&self, py: Python<'_>, run: &str, phase: &str, attempt: u64) -> PyResult<bool> {
        py.detach(|| self.0.before_phase(run, phase, attempt))
            .map_err(invalid)
    }
    fn trial_events<'py>(
        &self,
        py: Python<'py>,
        root: &str,
        positions: BTreeMap<String, u64>,
    ) -> PyResult<Bound<'py, PyList>> {
        let events = py
            .detach(|| evals::observe(&self.0, root, &positions))
            .map_err(invalid)?;
        let rows = PyList::empty(py);
        for event in &events {
            rows.append(crate::reads::event(py, event)?)?;
        }
        Ok(rows)
    }
    /// What the provider was sent for a request. An event carries it only
    /// while it is small, so read it here instead.
    fn request_audit<'py>(
        &self,
        py: Python<'py>,
        conversation: &str,
        invocation: &str,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        py.detach(|| self.0.request_audit(conversation, invocation))
            .map_err(invalid)?
            .map(|audit| crate::json_codec::to_python(py, &audit))
            .transpose()
    }
    fn durable_checkpoint<'py>(
        &self,
        py: Python<'py>,
        host: Vec<u8>,
    ) -> PyResult<(Bound<'py, PyBytes>, String)> {
        let bytes = py
            .detach(|| self.0.durable_checkpoint(host)?.encode())
            .map_err(invalid)?;
        let digest = runtime::storage::file_hash(&bytes);
        Ok((PyBytes::new(py, &bytes), digest))
    }
    fn restore<'py>(
        &self,
        py: Python<'py>,
        snapshot: Vec<u8>,
        digest: &str,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let saved = py
            .detach(|| {
                let saved = DurableCheckpoint::decode(&snapshot, digest)?;
                self.0.restore(&saved)?;
                Ok::<_, runtime::engine::Error>(saved)
            })
            .map_err(invalid)?;
        Ok(PyBytes::new(py, saved.host()))
    }
}

#[pyclass]
struct Meter(evals::Budget);
#[pymethods]
impl Meter {
    #[new]
    fn new(
        seconds: f64,
        limits: BTreeMap<String, u64>,
        counts: BTreeMap<String, u64>,
    ) -> PyResult<Self> {
        evals::Budget::new(seconds, limits, counts)
            .map(Self)
            .map_err(invalid)
    }
    #[getter]
    fn counts(&self) -> BTreeMap<String, u64> {
        self.0.counts().clone()
    }
    #[getter]
    fn reason(&self) -> Option<&str> {
        self.0.reason()
    }
    fn check(&mut self) -> Option<String> {
        self.0.check().err()
    }
    fn charge(&mut self, name: &str) -> Option<String> {
        self.0.charge(name).err()
    }
}

#[pyclass]
struct Worker(evals::Worker);
#[pymethods]
impl Worker {
    #[new]
    fn new(
        py: Python<'_>,
        program: String,
        args: Vec<String>,
        log: PathBuf,
        seconds: f64,
    ) -> PyResult<Self> {
        let timeout = Duration::try_from_secs_f64(seconds).map_err(invalid)?;
        py.detach(|| {
            let file = File::create_new(log)?;
            let mut cmd = Command::new(program);
            cmd.args(args).stdout(file.try_clone()?).stderr(file);
            Ok(Self(evals::Worker::spawn(&mut cmd, timeout)?))
        })
    }
    fn poll(&mut self, py: Python<'_>) -> PyResult<Option<i32>> {
        Ok(py.detach(|| self.0.poll())?)
    }
    fn cancel(&mut self, py: Python<'_>) -> PyResult<()> {
        Ok(py.detach(|| self.0.cancel())?)
    }
}

#[pyclass(frozen)]
struct Ledger(evals::Study);
#[pyclass(frozen)]
struct Admission(evals::Admission);
#[pyclass(frozen)]
struct Claim(evals::Claim);

#[pymethods]
impl Claim {
    #[getter]
    fn path(&self) -> PathBuf {
        self.0.path.clone()
    }
    #[getter]
    fn reused(&self) -> bool {
        self.0.reused
    }
}

#[pymethods]
impl Ledger {
    #[new]
    fn new(root: PathBuf, identity: &str) -> PyResult<Self> {
        evals::Study::open(&root, identity)
            .map(Self)
            .map_err(invalid)
    }
    fn admit(&self, plan: &str) -> PyResult<Admission> {
        self.0
            .admit(serde_json::from_str(plan).map_err(invalid)?)
            .map(Admission)
            .map_err(invalid)
    }
    fn load(&self, id: &str) -> PyResult<String> {
        serde_json::to_string(&self.0.load(id).map_err(invalid)?).map_err(invalid)
    }
}
#[pymethods]
impl Admission {
    #[getter]
    fn id(&self) -> &str {
        self.0.id()
    }
    #[getter]
    fn keys(&self) -> Vec<String> {
        self.0.keys().to_owned()
    }
    fn claim(&self, py: Python<'_>, index: usize, reconciliation: Option<&str>) -> PyResult<Claim> {
        py.detach(|| self.0.claim(index, reconciliation))
            .map(Claim)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))
    }
    fn check(&self, index: usize, outcome: &str) -> PyResult<()> {
        self.0
            .check(index, &serde_json::from_str(outcome).map_err(invalid)?)
            .map_err(invalid)
    }
}

#[pyfunction]
fn publish(py: Python<'_>, path: PathBuf, data: &[u8], append: bool) -> PyResult<()> {
    py.detach(|| {
        if append {
            evals::append_event(&path, data)
        } else {
            evals::publish(&path, data)
        }
    })?;
    Ok(())
}
#[pyfunction]
fn proposal(
    value: &str,
    allowed: Vec<String>,
    search: BTreeMap<String, Vec<String>>,
) -> PyResult<()> {
    let edits: evals::Proposal = serde_json::from_str(value).map_err(invalid)?;
    edits
        .validate(
            &allowed.into_iter().collect(),
            &search
                .into_iter()
                .map(|(k, v)| (k, v.into_iter().collect()))
                .collect(),
        )
        .map_err(invalid)
}
pub(super) fn register(api: &Bound<'_, PyModule>) -> PyResult<()> {
    api.add_class::<EvaluationEngine>()?;
    api.add_class::<Meter>()?;
    api.add_class::<Ledger>()?;
    api.add_class::<Worker>()?;
    api.add_function(wrap_pyfunction!(publish, api)?)?;
    api.add_function(wrap_pyfunction!(proposal, api)?)?;
    Ok(())
}
