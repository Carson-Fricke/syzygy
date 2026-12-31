//! How the window shows what happens around the conversation. The engine
//! words its notices for the model. Here each one names the event in a few
//! words and keeps the reason as detail, so none reads like a message.

use super::preview;
use crate::chats::{blocked_message, failure_reason, retrying, visible_notice};
use runtime::engine::{
    Lifecycle, StoredMessage,
    read::{self, Failure, NoticeKind, Returned, failures},
    sources,
};
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::desktop) enum Level {
    /// Progress worth keeping with the work it belongs to.
    Activity,
    /// Something failed that the turn went on without.
    Issue,
    /// Work was cut off and may still be running.
    Interrupted,
    /// Nothing continues until the operator sends a message.
    Blocked,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::desktop) struct Notice {
    pub title: String,
    pub detail: String,
    pub level: Level,
}

impl Notice {
    pub(super) fn new(level: Level, title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            detail: detail.into(),
            level,
        }
    }

    /// What `notice` shows, unless it is model context or a retry, which
    /// the composer reports while it lasts. `agent` names the child it is
    /// about, when a row launched it.
    pub(super) fn read(notice: &read::Notice, agent: Option<&str>) -> Option<Self> {
        // The tool call already appears in the work group. Its extra model
        // context belongs in replay, not in the conversation UI.
        if !visible_notice(notice)
            || notice.message.source == sources::TOOL
            || retrying(notice).is_some()
        {
            return None;
        }
        let because = |failure: &Option<Failure>| failure_reason(failure.as_ref());
        Some(match &notice.kind {
            NoticeKind::Blocked { failure, .. } => {
                let title = match failure.as_ref().map(|failure| failure.kind.as_str()) {
                    Some(failures::FILTERED) => "Response filtered",
                    Some(failures::REPLY_BLOCKED) => "Reply blocked",
                    Some(failures::REJECTED) => "Request rejected",
                    _ => "Reply failed",
                };
                Self::new(Level::Blocked, title, because(failure))
            }
            NoticeKind::Interrupted => Self::new(
                Level::Interrupted,
                "Interrupted",
                "Syzygy stopped during this turn. Work it had already started may still be running.",
            ),
            NoticeKind::Recovery { failure, .. } | NoticeKind::Continuation { failure, .. } => {
                Self::new(Level::Activity, "Continued automatically", because(failure))
            }
            NoticeKind::Yielded { .. } => {
                Self::new(Level::Activity, "Continued after other work", "")
            }
            NoticeKind::Unselected { reason } => Self::new(
                Level::Activity,
                "Summarized without selected evidence",
                reason,
            ),
            NoticeKind::ChildRecovering { failure, .. } => Self::new(
                Level::Activity,
                named("Agent", agent.unwrap_or_default(), "retrying"),
                because(failure),
            ),
            NoticeKind::ChildBlocked { role, failure, .. } => Self::new(
                // Its row carries the reason once the agent ends.
                if agent.is_some() {
                    Level::Activity
                } else {
                    Level::Issue
                },
                named("Agent", agent.unwrap_or(role), "blocked"),
                because(failure),
            ),
            NoticeKind::Usage { .. } | NoticeKind::BackgroundTask { .. } => return None,
            NoticeKind::Other => Self::text(notice.text()),
        })
    }

    /// How a child ended, when no agent row or workflow card shows it.
    /// `carded` says a card shows the status, but not why the run failed.
    pub(super) fn returned(returned: &Returned, carded: bool) -> Option<Self> {
        let fields = returned.message.message.content().result();
        let name = |key: &str| fields?.get(key)?.as_str();
        // The engine names both. A host's own outcome carries neither.
        let (kind, name) = match (name("role"), name("workflow")) {
            (Some(role), _) => ("Agent", role),
            (_, Some(workflow)) => ("Workflow", workflow),
            _ => return Some(Self::text(returned.message.message.content().text())),
        };
        let (level, ended) = match returned.status {
            Some(Lifecycle::Failed) => (Level::Issue, "failed"),
            _ if carded => return None,
            Some(Lifecycle::Cancelled) => (Level::Activity, "cancelled"),
            _ => (Level::Activity, "finished"),
        };
        let detail = fields.and_then(outcome_reason).unwrap_or_default();
        Some(Self::new(level, named(kind, name, ended), detail))
    }

    fn text(text: &str) -> Self {
        let title = preview(text);
        let detail = if title == text { "" } else { text };
        Self::new(Level::Activity, title, detail)
    }

    /// The reason, and what a chat that ends here needs to go on.
    pub(in crate::desktop) fn guidance(&self) -> String {
        match self.level {
            Level::Blocked => blocked_message(&self.detail),
            _ => self.detail.clone(),
        }
    }
}

fn named(kind: &str, name: &str, ended: &str) -> String {
    if name.is_empty() {
        format!("{kind} {ended}")
    } else {
        format!("{kind} {name} {ended}")
    }
}

/// Why the child `message` reports on failed, on one line.
pub(super) fn problem(message: &StoredMessage) -> Option<String> {
    let reason = outcome_reason(message.message.content().result()?)?;
    Some(reason.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Why a child failed, as its host or its own completion worded it.
fn outcome_reason(fields: &Map<String, Value>) -> Option<String> {
    fn read(value: &Value) -> Option<String> {
        match value {
            Value::String(text) => Some(text.trim().to_owned()).filter(|text| !text.is_empty()),
            Value::Object(fields) => outcome_reason(fields),
            _ => None,
        }
    }
    ["error", "failure", "reason", "message", "result"]
        .iter()
        .find_map(|key| read(fields.get(*key)?))
}
