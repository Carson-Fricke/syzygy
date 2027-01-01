//! What a command that outlives its call tells its conversation. The news
//! wakes the conversation, so a model that ended its turn hears of it.
//!
//! The engine records an end as the job's own, which the model's profile
//! words. A monitor's event exists only as its message, so that one is input.

use std::sync::Arc;

use runtime::{
    contracts::session::{MessageContent, MessageDirection, SessionMessage},
    engine::{Delivery, Error, sources},
};
use serde_json::json;

use super::{Ended, Owner};

/// News of a background task, in the words of the harness that started it.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub text: String,
    /// One line for the operator.
    pub summary: String,
    /// The call that started the task, when the harness knows it.
    pub call: Option<String>,
}

impl Notice {
    /// The plain words for how `ended`, a command shown as `label`, ended.
    pub fn plain(ended: &Ended, label: &str) -> Self {
        let status = match (ended.timed_out, ended.stopped, ended.code) {
            (true, ..) => "timed out",
            (_, true, _) => "stopped",
            (_, _, Some(0)) => "completed",
            _ => "failed",
        };
        // A label can be a whole script. Its first line names it well enough.
        let label: String = label
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(120)
            .collect();
        let summary = format!("{status} · {label}");
        Self {
            text: summary.clone(),
            summary,
            call: None,
        }
    }

    /// The end of task `ended`. One that was stopped on purpose, or because
    /// the app closes, is no reason to start work.
    pub(super) fn end(self, ended: &Ended) -> Result<Delivery, Error> {
        let delivery = self.delivery(&ended.id, "job_wakeup", MessageDirection::Instruction)?;
        Ok(if ended.stopped {
            delivery.quiet()
        } else {
            delivery
        })
    }

    /// `kind` is the field by which the engine knows the task it is about.
    fn delivery(
        self,
        id: &str,
        kind: &str,
        direction: MessageDirection,
    ) -> Result<Delivery, Error> {
        let content = MessageContent::new(self.text, sources::TOOL, None, None, Vec::new())?;
        let message = SessionMessage::new(
            format!("task-notification-{id}"),
            direction,
            Arc::new(content),
            0,
        )?;
        let mut data = json!({"summary": self.summary});
        data[kind] = id.into();
        if let Some(call) = self.call {
            data["tool_call_id"] = call.into();
        }
        Ok(Delivery::new(message, sources::TOOL).data(data))
    }
}

/// Tell `owner`'s conversation of `event`, something a monitor saw.
pub fn report(owner: &Owner, event: &str, notice: Notice) {
    if let Ok(delivery) = notice.delivery(event, "monitor_event", MessageDirection::Incoming) {
        // A conversation removed meanwhile has no one left to tell.
        let _ = owner.engine.deliver(&owner.conversation, delivery);
    }
}
