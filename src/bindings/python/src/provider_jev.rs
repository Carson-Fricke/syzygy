//! Rank bounded canonical evidence excerpts behind the caller's audit boundary.

use pyo3::{
    PyTraverseError, PyVisit,
    exceptions::{PyOSError, PyValueError},
    prelude::*,
    types::{PyBool, PyCFunction, PyDict, PyFloat, PyInt, PyList, PySlice, PyTuple},
};

use crate::{copy_payload, messages::is_mapping};

const BATCH_SIZE: usize = 16;
const EXCERPT_SIZE: isize = 8_000;
const SCORE_ERROR: &str = "Jev response omitted a valid evidence score";

#[pyclass(module = "syzygy", subclass)]
struct JevEvidenceRanker {
    api_key: String,
    client: Option<Py<PyAny>>,
}

fn send<'py>(
    py: Python<'py>,
    api_key: &str,
    client: Option<&Bound<'py, PyAny>>,
    request: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let httpx = py.import("httpx")?;
    let post = match client {
        Some(client) => client.getattr("post")?,
        None => httpx.getattr("post")?,
    };
    let headers = PyDict::new(py);
    headers.set_item("Authorization", format!("Bearer {api_key}"))?;
    let options = PyDict::new(py);
    options.set_item("headers", headers)?;
    options.set_item("json", copy_payload(py, Some(request))?)?;
    options.set_item("timeout", 20)?;
    let value = (|| {
        let response = post.call(("https://api.typesafe.ai/v1/systemone",), Some(&options))?;
        response.call_method0("raise_for_status")?;
        response.call_method0("json")
    })();
    let value = match value {
        Err(error)
            if error.is_instance_of::<PyValueError>(py)
                || error.matches(py, httpx.getattr("HTTPError")?)? =>
        {
            let unavailable = PyOSError::new_err("Optional Jev evidence selection was unavailable");
            unavailable.set_cause(py, Some(error));
            return Err(unavailable);
        }
        result => result?,
    };
    if !is_mapping(&value)? {
        return Err(PyValueError::new_err("invalid Jev response"));
    }
    Ok(value)
}

fn excerpt<'py>(text: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    text.get_item(PySlice::new(text.py(), 0, EXCERPT_SIZE, 1))
}

fn rank_request<'py>(
    focus: &Bound<'py, PyAny>,
    batch: &Bound<'py, PyAny>,
    start: usize,
) -> PyResult<(Bound<'py, PyTuple>, Bound<'py, PyDict>)> {
    let py = focus.py();
    let json = py.import("json")?;
    let fields = PyDict::new(py);
    fields.set_item("ensure_ascii", false)?;
    let excerpts = PyDict::new(py);
    let questions = PyDict::new(py);
    let mut evidence = Vec::new();
    for (offset, group) in batch.try_iter()?.enumerate() {
        let index = start + offset;
        let mut rows = Vec::new();
        for message in group?.try_iter()? {
            let message = message?;
            rows.push(message.call_method0("as_dict")?);
            evidence.push(message);
        }
        let encoded = json.call_method("dumps", (PyList::new(py, rows)?,), Some(&fields))?;
        let key = index.to_string();
        excerpts.set_item(&key, excerpt(&encoded)?)?;
        let question = PyDict::new(py);
        question.set_item("type", "noul")?;
        question.set_item("instructions", format!(
            "Group {index} contains exact evidence, identifiers, constraints, or unresolved failure details that should be retained verbatim alongside a task summary for continued work. Routine status chatter and easily recoverable details do not require verbatim retention."
        ))?;
        questions.set_item(key, question)?;
    }
    let state = PyDict::new(py);
    state.set_item("task_focus", excerpt(focus)?)?;
    state.set_item("groups", excerpts)?;
    let request = PyDict::new(py);
    request.set_item("model", "jev-latest")?;
    request.set_item("state", state)?;
    request.set_item("questions", questions)?;
    Ok((PyTuple::new(py, evidence)?, request))
}

fn collect_scores(
    response: &Bound<'_, PyAny>,
    indices: std::ops::Range<usize>,
    scores: &mut Vec<(f64, usize)>,
) -> PyResult<()> {
    let answers = response.call_method1("get", ("answers",))?;
    if !is_mapping(&answers)? {
        return Err(PyValueError::new_err("Jev response omitted answers"));
    }
    for index in indices {
        let answer = answers.call_method1("get", (index.to_string(),))?;
        if !is_mapping(&answer)? {
            return Err(PyValueError::new_err(SCORE_ERROR));
        }
        let value = answer.call_method1("get", ("noul",))?;
        if value.is_instance_of::<PyBool>()
            || !(value.is_instance_of::<PyInt>() || value.is_instance_of::<PyFloat>())
        {
            return Err(PyValueError::new_err(SCORE_ERROR));
        }
        let value = value.extract::<f64>()?;
        if !(0.0..=1.0).contains(&value) {
            return Err(PyValueError::new_err(SCORE_ERROR));
        }
        if value >= 0.5 {
            scores.push((value, index));
        }
    }
    Ok(())
}

#[pymethods]
impl JevEvidenceRanker {
    #[new]
    #[pyo3(signature = (api_key, *, client = None))]
    fn new(api_key: String, client: Option<Py<PyAny>>) -> Self {
        Self { api_key, client }
    }

    #[pyo3(signature = (groups, *, focus, audit))]
    fn rank<'py>(
        &self,
        groups: &Bound<'py, PyAny>,
        focus: &Bound<'py, PyAny>,
        audit: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyTuple>> {
        let py = groups.py();
        let mut scores = Vec::new();
        let count = groups.len()?;
        for start in (0..count).step_by(BATCH_SIZE) {
            let end = start.saturating_add(BATCH_SIZE).min(count);
            let batch = groups.get_item(PySlice::new(py, start as isize, end as isize, 1))?;
            let (evidence, request) = rank_request(focus, &batch, start)?;
            let retained = request.clone().unbind();
            let api_key = self.api_key.clone();
            let client = self.client.as_ref().map(|client| client.clone_ref(py));
            let invoke = PyCFunction::new_closure(
                py,
                Some(c"send"),
                None,
                move |args: &Bound<'_, PyTuple>, _| {
                    let py = args.py();
                    send(
                        py,
                        &api_key,
                        client.as_ref().map(|client| client.bind(py)),
                        retained.bind(py).as_any(),
                    )
                    .map(Bound::unbind)
                },
            )?;
            let response = audit.call1((evidence, request, invoke))?;
            collect_scores(&response, start..end, &mut scores)?;
        }
        scores.sort_by(|left, right| {
            right
                .0
                .total_cmp(&left.0)
                .then_with(|| left.1.cmp(&right.1))
        });
        PyTuple::new(py, scores.into_iter().map(|(_, index)| index))
    }

    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.client)
    }

    fn __clear__(&mut self) {
        self.client = None;
    }
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<JevEvidenceRanker>()
}
