//! How a turn leaves work it cannot finish now: continued later, blocked until
//! new input, or failed, with the notices the model and its supervisor read.

use super::*;
use std::{sync::Arc, time::Duration};

use serde_json::{Map, Value, json};
use syzygy_runtime_contracts::{
    MessageDirection,
    session::{MessageContent, SessionMessage},
};
use syzygy_runtime_storage::NewEntry;

use crate::{
    Append, Error, Kind,
    entries::{self, Meta, sources},
    model::TRUNCATED,
    state::State,
};

impl Turn<'_> {
    /// The conversation told about this one's interruptions: the spec's
    /// `returns_to`, or the parent. A workflow run never runs a model, so a
    /// phase agent's notices go on to the conversation that launched the
    /// run. None when there is no such conversation any more.
    fn supervisor(&self) -> Result<Option<String>, Error> {
        let returns = self
            .conversation
            .spec
            .as_ref()
            .and_then(|spec| spec.get("returns_to"));
        let mut supervisor = returns
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| self.conversation.parent.clone());
        for _ in 0..256 {
            let Some(id) = &supervisor else {
                return Ok(None);
            };
            let found = match self.engine.conversation(id) {
                Ok(found) => found,
                Err(Error::NotFound(_)) => return Ok(None),
                Err(error) => return Err(error),
            };
            if found.kind != Kind::Workflow {
                return Ok(supervisor);
            }
            supervisor = found.parent;
        }
        Err(Error::Invalid("conversations nest too deeply".into()))
    }

    /// A notice for the supervising conversation, which wakes it. Its id
    /// makes a repeated notice join the first.
    fn report(
        &self,
        id: String,
        text: String,
        result: Map<String, Value>,
    ) -> Result<Option<Append>, Error> {
        let Some(supervisor) = self.supervisor()? else {
            return Ok(None);
        };
        let content = MessageContent::new(text, sources::RUNTIME, None, Some(result), Vec::new())?;
        let message = SessionMessage::new(id, MessageDirection::Incoming, Arc::new(content), 0)?;
        let entry = entries::message(
            &message,
            &Value::Null,
            Meta {
                source: sources::CHILD,
                actor: None,
                wake: true,
                answers: None,
            },
        )?;
        Ok(Some(Append {
            conversation: supervisor,
            entries: vec![entry],
        }))
    }

    /// Write `own` with the supervisor's notice in the same append. A
    /// supervisor that is gone needs no notice.
    fn write_reporting(&mut self, own: &[NewEntry], report: Option<Append>) -> Result<(), Error> {
        let Some(report) = report else {
            return self.write(own, &[]);
        };
        match self.write(own, std::slice::from_ref(&report)) {
            Err(Error::Invalid(_)) => self.write(own, &[]),
            written => written,
        }
    }

    /// The next continuation's attempt and time: 30·2^(n−1) seconds, at
    /// most 300, or longer when the provider asked, up to a day.
    pub(crate) fn continuation(&self, state: &State, retry_after: Option<Duration>) -> (u32, u64) {
        let settings = self.engine.settings();
        let attempt = state.continuation_attempt();
        let delay = syzygy_session_policy::continuation_delay(
            settings.continuation,
            settings.continuation_cap,
            attempt,
            retry_after,
        );
        (attempt, self.engine.later(delay))
    }

    /// A host port could not answer now: continue later with its failure.
    /// What the turn has read is covered, so only newer input resumes the
    /// conversation sooner.
    pub(crate) fn interrupted(&mut self, state: &State, failure: Value) -> Result<Next, Error> {
        self.now = false;
        let schedule = self.continuation(state, None);
        self.continue_later(state, failure, schedule, state.newest, Vec::new())
    }

    /// Continue automatically later: a notice the model will read, a
    /// `retry` status that holds the work until its time unless input past
    /// `covered` arrives, and a notice to the supervisor at attempts 1, 4,
    /// 16 and 64.
    pub(crate) fn continue_later(
        &mut self,
        state: &State,
        failure: Value,
        (attempt, at): (u32, u64),
        covered: u64,
        mut own: Vec<NewEntry>,
    ) -> Result<Next, Error> {
        let n = state.statuses.len() + 1;
        let detail = if failure["kind"] == "provider_truncated" {
            TRUNCATED.trim_end_matches('.')
        } else {
            failure
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or(SLICE_FINISHED)
        };
        let mut result = Map::new();
        result.insert(
            "continuation".into(),
            json!({"attempt": attempt, "resume_at": seconds(at)}),
        );
        result.insert("failure".into(), failure.clone());
        own.push(notice(
            format!("notice:status:{n}"),
            continuation_text(detail),
            Some(result),
        )?);
        own.push(entries::status(
            n,
            json!({"state": "retry", "at": at, "attempt": attempt, "position": covered, "failure": failure}),
        ));
        let reported = failure.get("kind").and_then(Value::as_str) != Some("completion_required");
        let report = if matches!(attempt, 1 | 4 | 16 | 64) && reported {
            let child = &self.conversation.id;
            let text = format!(
                "Child {child} encountered a technical interruption and is automatically continuing. \
                Inspect retained outcomes and redirect if useful; do not duplicate pending submissions."
            );
            let mut result = Map::new();
            result.insert(
                "childRecovery".into(),
                json!({"sub_agent_id": child, "failure": failure}),
            );
            self.report(format!("report:recovery:{child}:status:{n}"), text, result)?
        } else {
            None
        };
        self.write_reporting(&own, report)?;
        Ok(Next::Continue)
    }

    /// Block at the input position a rejected request covered: only input
    /// past it resumes the conversation. The supervisor is told once.
    pub(crate) fn block(
        &mut self,
        state: &State,
        covered: u64,
        failure: Value,
        own: Vec<NewEntry>,
    ) -> Result<Next, Error> {
        let message = failure
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("the provider rejected the request")
            .to_owned();
        if failure["kind"] == "reply_blocked" {
            let text = format!("{message}. Send a new message to continue.");
            self.stand(state, covered, failure, own, text, &message, true)?;
            return Ok(Next::Continue);
        }
        if failure["kind"] == "provider_filtered" {
            let text = format!(
                "The provider filtered this response. {message} The conversation will resume when a new message arrives."
            );
            let reported = format!("the provider filtered its response: {message}");
            self.stand(state, covered, failure, own, text, &reported, true)?;
            return Ok(Next::Continue);
        }
        let rejection = rejection(&failure);
        let category = if failure["status"]
            .as_u64()
            .is_some_and(|n| (400..500).contains(&n))
        {
            " as a client error"
        } else {
            ""
        };
        let text = format!(
            "Reply interrupted: {message}. The provider rejected the request{category} ({rejection}), \
            which automatic retry cannot fix, so this conversation is blocked and will not continue automatically. \
            It resumes when a new message arrives."
        );
        let reported =
            format!("the provider rejected its model request{category} ({rejection}): {message}");
        self.stand(state, covered, failure, own, text, &reported, true)?;
        Ok(Next::Continue)
    }

    /// Block after a fault in the provider's own code: the notice shows the
    /// failure and the conversation waits for new input. For a workflow
    /// executor the host receives the fault and settles the run.
    pub(crate) fn halt(
        &mut self,
        state: &State,
        covered: u64,
        failure: Value,
        own: Vec<NewEntry>,
    ) -> Result<(), Error> {
        let message = failure
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("the model request failed")
            .to_owned();
        let text = format!("Reply interrupted: {message}");
        let reported = format!("its model request failed unexpectedly: {message}");
        self.stand(state, covered, failure, own, text, &reported, false)
    }

    /// Write a block: the notice, the `blocked` status at the input position
    /// the failed request covered, and one notice to the supervisor.
    #[allow(clippy::too_many_arguments)]
    fn stand(
        &mut self,
        state: &State,
        covered: u64,
        failure: Value,
        mut own: Vec<NewEntry>,
        text: String,
        reported: &str,
        client_rejection: bool,
    ) -> Result<(), Error> {
        let n = state.statuses.len() + 1;
        let notice_id = format!("notice:status:{n}");
        let mut result = Map::new();
        result.insert("failure".into(), failure.clone());
        if client_rejection {
            result.insert("blocked".into(), json!({"input_position": covered}));
        }
        own.push(notice(notice_id.clone(), text, Some(result))?);
        own.push(entries::status(n, json!({"state": "blocked", "position": covered, "failure": failure, "notice": notice_id})));
        // A fatal executor fault propagates to the workflow host. Waking the
        // caller here races its terminal return and wrongly advises it to
        // resume the failed phase. Rejections still need a supervisor.
        if !client_rejection
            && crate::Agent::assignment(&self.conversation)
                .and_then(|spec| spec.workflow)
                .is_some_and(|binding| binding.executor)
        {
            return self.write(&own, &[]);
        }
        let child = &self.conversation.id;
        let agent = crate::Agent::assignment(&self.conversation);
        let role = agent.as_ref().map_or(self.conversation.kind.as_str(), |a| {
            a.config.spec().name.as_str()
        });
        let text = format!(
            "Child {role} ({child}) is blocked: {reported}. \
            It will not continue automatically. It resumes when it receives a new message, for example \
            after the cause is fixed; it can also be redirected or cancelled. Its retained results and \
            pending job IDs remain available; do not duplicate its submissions."
        );
        let mut result = Map::new();
        result.insert(
            "childBlocked".into(),
            json!({"sub_agent_id": child, "role": role, "failure": failure, "evidence_message_id": notice_id}),
        );
        let report = self.report(format!("report:blocked:{child}:status:{n}"), text, result)?;
        self.write_reporting(&own, report)
    }
}

/// A runtime notice the model reads with its next request. It never wakes
/// the conversation by itself.
pub(crate) fn notice(
    id: String,
    text: String,
    result: Option<Map<String, Value>>,
) -> Result<NewEntry, Error> {
    let content = MessageContent::new(text, sources::RUNTIME, None, result, Vec::new())?;
    let message = SessionMessage::new(id, MessageDirection::Incoming, Arc::new(content), 0)?;
    entries::message(
        &message,
        &Value::Null,
        Meta {
            source: sources::RUNTIME,
            actor: None,
            wake: false,
            answers: None,
        },
    )
}

pub(crate) fn continuation_text(detail: &str) -> String {
    format!(
        "Automatically continuing this task: {detail}. \
        Resume from retained results and pending job IDs; reconcile uncertain mutations before any new submission. \
        Repair rejected arguments from their exact violations. If an approach repeatedly fails, change it, \
        use smaller executable steps, or return a scoped technical blocker to your supervisor. \
        Routine recovery requires no operator response."
    )
}

fn rejection(failure: &Value) -> String {
    let kind = failure
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("provider_rejected");
    match failure.get("status").filter(|status| !status.is_null()) {
        Some(status) => format!("{kind}, HTTP {status}"),
        None => kind.to_owned(),
    }
}

fn seconds(millis: u64) -> f64 {
    millis as f64 / 1000.0
}
