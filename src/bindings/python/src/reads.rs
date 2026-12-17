//! The engine's typed reads as Python values, for a binding that wraps the
//! engine: events, transcripts and statuses become dicts of plain values,
//! and each message they hold becomes a row whose `message` is a
//! `SessionMessage`.

use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyDict, PyList},
};
use runtime::engine::{
    Deleted, StoredMessage, Tracked,
    read::{Event, Fact, Status, Transcript},
};
use serde_json::Value;

use crate::{
    json_codec::{object, to_python},
    messages::SessionMessage,
};

/// A message as a row: its position, id, host data, source, actor, whether
/// it wakes, what it answers, and the message itself.
pub fn stored<'py>(py: Python<'py>, message: &StoredMessage) -> PyResult<Bound<'py, PyDict>> {
    let row = PyDict::new(py);
    row.set_item("position", message.position())?;
    row.set_item("id", message.id())?;
    row.set_item("data", to_python(py, &message.data)?)?;
    row.set_item("source", &message.source)?;
    row.set_item("actor", &message.actor)?;
    row.set_item("wake", message.wake)?;
    row.set_item("answers", &message.answers)?;
    row.set_item(
        "message",
        SessionMessage::wrap(py, message.message.clone())?,
    )?;
    Ok(row)
}

/// An event as a dict: its conversation, position, id, `type` and
/// `detail`. Input's detail is its message row; the detail of a reply, a
/// call result, a return or a notice holds its message row as `message`.
pub fn event<'py>(py: Python<'py>, event: &Event) -> PyResult<Bound<'py, PyDict>> {
    let row = plain(py, serde_json::to_value(event))?;
    if let Some(message) = event.fact.message() {
        let message = stored(py, message)?;
        match &event.fact {
            Fact::Input(_) => row.set_item("detail", message)?,
            _ => detail(&row)?.set_item("message", message)?,
        }
    }
    Ok(row)
}

/// A status as a dict whose `state` names it.
pub fn status<'py>(py: Python<'py>, status: &Status) -> PyResult<Bound<'py, PyDict>> {
    plain(py, serde_json::to_value(status))
}

/// A transcript as a dict of its fields and `consumed`, the newest input
/// position its requests covered or a host acknowledged. Its turns'
/// inputs are message rows, their events and the other events are
/// [`event`] dicts, and each call's result holds its message row.
pub fn transcript<'py>(py: Python<'py>, transcript: &Transcript) -> PyResult<Bound<'py, PyDict>> {
    let row = plain(py, serde_json::to_value(transcript))?;
    row.set_item("consumed", transcript.consumed())?;
    let turns = PyList::empty(py);
    for turn in &transcript.turns {
        let shown = PyDict::new(py);
        shown.set_item("input", stored(py, &turn.input)?)?;
        shown.set_item("events", events(py, &turn.events)?)?;
        shown.set_item(
            "end",
            to_python(py, &json(serde_json::to_value(turn.end))?)?,
        )?;
        turns.append(shown)?;
    }
    row.set_item("turns", turns)?;
    row.set_item("other", events(py, &transcript.other)?)?;
    let calls = row
        .get_item("calls")?
        .ok_or_else(|| PyValueError::new_err("a transcript lists its calls"))?;
    for (call, shown) in transcript.calls.iter().zip(calls.try_iter()?) {
        if let Some(result) = &call.result {
            let result_row = shown?.get_item("result")?;
            result_row.set_item("message", stored(py, &result.message)?)?;
        }
    }
    Ok(row)
}

/// A job as a dict: its `conversation`, the submitted `job` (`id`, `kind`,
/// `detail`), its `state`, and its `start` and newest `end` when it has
/// them.
pub fn job<'py>(py: Python<'py>, tracked: &Tracked) -> PyResult<Bound<'py, PyDict>> {
    plain(py, serde_json::to_value(tracked))
}

/// A deleted conversation tree's record as a dict: its root's `id`, `kind`,
/// `metadata` and, for a chat, its last `attributes`.
pub fn deleted<'py>(py: Python<'py>, record: &Deleted) -> PyResult<Bound<'py, PyDict>> {
    plain(py, serde_json::to_value(record))
}

fn events<'py>(py: Python<'py>, events: &[Event]) -> PyResult<Bound<'py, PyList>> {
    let list = PyList::empty(py);
    for one in events {
        list.append(event(py, one)?)?;
    }
    Ok(list)
}

fn detail<'py>(row: &Bound<'py, PyDict>) -> PyResult<Bound<'py, PyAny>> {
    row.get_item("detail")?
        .ok_or_else(|| PyValueError::new_err("an event has a detail"))
}

fn json(value: serde_json::Result<Value>) -> PyResult<Value> {
    value.map_err(|error| PyValueError::new_err(error.to_string()))
}

fn plain(py: Python<'_>, value: serde_json::Result<Value>) -> PyResult<Bound<'_, PyDict>> {
    match json(value)? {
        Value::Object(fields) => object(py, &fields),
        _ => Err(PyValueError::new_err("a typed read is a JSON object")),
    }
}
