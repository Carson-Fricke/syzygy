//! Jobs: work a conversation hands off and hears back from later, such as a
//! study a workflow run submits to an outside service, or a command left
//! running in the background.
//!
//! A job is submitted, may start, and ends with a result or a failure. Each
//! step is an entry in the conversation that owns the job, so the job's life
//! sits in the log beside the work it serves, and an outstanding job is a
//! submission nothing has answered. A job's id is unique in its workspace.
//! The engine knows nothing of what a job does: its kind names the work, and
//! each step's detail is the host's. A conversation that waits for a job
//! awaits its id as a return; ending a job does not deliver that answer.
//!
//! A job that succeeded stays succeeded. One that failed can end again, as
//! when an outside service reports the real outcome after the host gave up
//! on it; the newest end is its outcome.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use syzygy_runtime_storage::{Entry, NewEntry, Query, Write};

use crate::{
    Append, Delivery, Engine, Error,
    entries::kinds::{JOB, JOB_FINISHED, JOB_STARTED},
};

/// A job as it was submitted: its `job` entry's body.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Job {
    pub id: String,
    /// What work it is, such as a tool's name.
    pub kind: String,
    /// The host's record of the submission.
    #[serde(default)]
    pub detail: Value,
}

impl Job {
    pub fn new(id: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: kind.into(),
            detail: Value::Null,
        }
    }

    pub fn with_detail(mut self, detail: Value) -> Self {
        self.detail = detail;
        self
    }
}

/// A job's start: its `job.started` entry's body.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct JobStart {
    pub id: String,
    #[serde(default)]
    pub detail: Value,
}

/// How a job ended: its `job.finished` entry's body.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct JobEnd {
    pub id: String,
    pub ok: bool,
    /// What the work produced.
    #[serde(default)]
    pub result: Value,
    /// What went wrong, for a job that failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    #[serde(default)]
    pub detail: Value,
}

impl JobEnd {
    pub fn succeeded(id: impl Into<String>, result: Value) -> Self {
        Self {
            id: id.into(),
            ok: true,
            result,
            failure: None,
            detail: Value::Null,
        }
    }

    pub fn failed(id: impl Into<String>, failure: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            ok: false,
            result: Value::Null,
            failure: Some(failure.into()),
            detail: Value::Null,
        }
    }

    pub fn with_result(mut self, result: Value) -> Self {
        self.result = result;
        self
    }

    pub fn with_detail(mut self, detail: Value) -> Self {
        self.detail = detail;
        self
    }
}

/// Where a job stands.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Submitted,
    Running,
    Succeeded,
    Failed,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Submitted => "submitted",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
        }
    }

    /// Whether the job ended.
    pub fn ended(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed)
    }
}

/// A job as its entries hold it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Tracked {
    /// The conversation that owns it.
    pub conversation: String,
    pub job: Job,
    pub state: JobState,
    pub start: Option<JobStart>,
    /// Its newest end.
    pub end: Option<JobEnd>,
}

impl Tracked {
    fn fold(conversation: String, job: Job, steps: &[Entry]) -> Result<Self, Error> {
        let mut tracked = Self {
            conversation,
            job,
            state: JobState::Submitted,
            start: None,
            end: None,
        };
        for step in steps {
            match step.kind.as_str() {
                JOB_STARTED => {
                    tracked.start = Some(body(step)?);
                    if tracked.state == JobState::Submitted {
                        tracked.state = JobState::Running;
                    }
                }
                JOB_FINISHED => {
                    let end: JobEnd = body(step)?;
                    tracked.state = if end.ok {
                        JobState::Succeeded
                    } else {
                        JobState::Failed
                    };
                    tracked.end = Some(end);
                }
                _ => {}
            }
        }
        Ok(tracked)
    }
}

fn body<T: serde::de::DeserializeOwned>(entry: &Entry) -> Result<T, Error> {
    serde_json::from_value(entry.body.clone())
        .map_err(|error| Error::Invalid(format!("unreadable entry {:?}: {error}", entry.id)))
}

fn submitted_id(job: &str) -> String {
    format!("job:{job}")
}

impl Engine {
    /// Hand off a job that `conversation` owns. Submitting the same job
    /// again returns it as it stands; another job under its id is refused.
    pub fn submit(&self, conversation: &str, job: Job) -> Result<Tracked, Error> {
        if job.id.trim().is_empty() || job.kind.trim().is_empty() {
            return Err(Error::Invalid("a job has an id and a kind".into()));
        }
        if let Some(existing) = self.job(&job.id)? {
            if existing.conversation != conversation || existing.job != job {
                return Err(Error::Conflict(format!(
                    "job {:?} was submitted for other work",
                    job.id
                )));
            }
            return Ok(existing);
        }
        self.conversation(conversation)?;
        let entry = NewEntry::new(submitted_id(&job.id), JOB, json!(job)).with("job", &job.id);
        self.write(conversation, &[entry])?;
        Ok(Tracked {
            conversation: conversation.into(),
            job,
            state: JobState::Submitted,
            start: None,
            end: None,
        })
    }

    /// Record that a submitted job started. Starting a running job again
    /// returns it as it stands.
    pub fn start_job(&self, start: JobStart) -> Result<Tracked, Error> {
        let tracked = self.tracked(&start.id)?;
        match tracked.state {
            JobState::Running => return Ok(tracked),
            JobState::Submitted => {}
            state => {
                return Err(Error::Invalid(format!(
                    "job {:?} cannot start while {}",
                    start.id,
                    state.as_str()
                )));
            }
        }
        let entry = NewEntry::new(
            format!("job:{}:started", start.id),
            JOB_STARTED,
            json!(start),
        )
        .with("job", &start.id);
        self.write(&tracked.conversation, &[entry])?;
        self.tracked(&start.id)
    }

    /// Record how a job ended. A job that succeeded keeps its outcome, and
    /// this returns it unchanged.
    pub fn finish_job(&self, end: JobEnd) -> Result<Tracked, Error> {
        self.finish(end, None)
    }

    /// As `finish_job`, telling the job's conversation in the same append. A
    /// request then sees both or neither, so the notice never wakes the
    /// conversation for an end its model has already read.
    pub fn finish_job_with(&self, end: JobEnd, notice: &Delivery) -> Result<Tracked, Error> {
        self.finish(end, Some(notice))
    }

    fn finish(&self, end: JobEnd, notice: Option<&Delivery>) -> Result<Tracked, Error> {
        let tracked = self.tracked(&end.id)?;
        if tracked.state == JobState::Succeeded {
            return Ok(tracked);
        }
        let ends = self.log().read(
            &Query::conversation(self.workspace(), &tracked.conversation)
                .kinds(&[JOB_FINISHED])
                .metadata(&[("job", &end.id)]),
        )?;
        let entry = NewEntry::new(
            format!("job:{}:finished:{}", end.id, ends.len() + 1),
            JOB_FINISHED,
            json!(end),
        )
        .with("job", &end.id)
        .answering(submitted_id(&end.id));
        let mut entries = vec![entry];
        if let Some(notice) = notice {
            entries.extend(Append::delivery(&tracked.conversation, notice)?.entries);
        }
        self.write(&tracked.conversation, &entries)?;
        self.tracked(&end.id)
    }

    /// The job with this id, wherever it is in the workspace.
    pub fn job(&self, id: &str) -> Result<Option<Tracked>, Error> {
        let entries = self.log().read(
            &Query::workspace(self.workspace())
                .kinds(&[JOB, JOB_STARTED, JOB_FINISHED])
                .metadata(&[("job", id)]),
        )?;
        let Some(submitted) = entries.iter().find(|entry| entry.kind == JOB) else {
            return Ok(None);
        };
        let conversation = submitted.conversation.clone();
        let steps: Vec<Entry> = entries
            .iter()
            .filter(|entry| entry.conversation == conversation)
            .cloned()
            .collect();
        Tracked::fold(conversation, body(submitted)?, &steps).map(Some)
    }

    /// The jobs of one conversation, or of the whole workspace, in the order
    /// they were submitted.
    pub fn jobs(&self, conversation: Option<&str>) -> Result<Vec<Tracked>, Error> {
        let kinds = [JOB, JOB_STARTED, JOB_FINISHED];
        let query = match conversation {
            Some(conversation) => Query::conversation(self.workspace(), conversation),
            None => Query::workspace(self.workspace()),
        };
        let entries = self.log().read(&query.kinds(&kinds))?;
        let mut jobs = Vec::new();
        for submitted in entries.iter().filter(|entry| entry.kind == JOB) {
            let id = submitted.metadata.get("job").cloned().unwrap_or_default();
            let steps: Vec<Entry> = entries
                .iter()
                .filter(|entry| {
                    entry.conversation == submitted.conversation
                        && entry.metadata.get("job") == Some(&id)
                })
                .cloned()
                .collect();
            jobs.push(Tracked::fold(
                submitted.conversation.clone(),
                body(submitted)?,
                &steps,
            )?);
        }
        Ok(jobs)
    }

    fn tracked(&self, id: &str) -> Result<Tracked, Error> {
        self.job(id)?
            .ok_or_else(|| Error::NotFound(format!("job {id:?}")))
    }

    fn write(&self, conversation: &str, entries: &[NewEntry]) -> Result<(), Error> {
        self.log().append(
            self.workspace(),
            &[Write {
                conversation,
                after: None,
                entries,
            }],
        )?;
        Ok(())
    }
}
