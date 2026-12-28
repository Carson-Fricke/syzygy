//! Activity is delivered from committed source messages. Each reader's
//! inputs and the corresponding run cursor land in one conditional append.
use super::{AgentRefView, Definition, Ledger, PhaseKind, graph::Record};
use crate::{
    Engine, Error, StoredMessage,
    agents::incoming_result,
    entries::{self, kinds, sources},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use syzygy_runtime_storage::{Hold, Query, Write};

/// Only this explicit projection crosses conversations. Identity and
/// provenance always come from the committed source and subscription.
pub struct ProjectedActivity {
    pub text: String,
    pub payload: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct FeedEndpoint {
    pub phase: String,
    /// None selects the phase executor. A role selects matching helpers.
    pub participant: Option<String>,
}
impl FeedEndpoint {
    pub fn root(phase: impl Into<String>) -> Self {
        Self {
            phase: phase.into(),
            participant: None,
        }
    }
    pub fn participant(phase: impl Into<String>, role: impl Into<String>) -> Self {
        Self {
            phase: phase.into(),
            participant: Some(role.into()),
        }
    }
    fn matches(&self, a: &AgentRefView) -> bool {
        a.phase == self.phase
            && match &self.participant {
                None => a.owner.is_none(),
                Some(role) => a.owner.is_some() && &a.role == role,
            }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FeedRule {
    pub publisher: FeedEndpoint,
    pub subscriber: FeedEndpoint,
    pub projection: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FeedUpdate {
    pub source_position: u64,
    pub text: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Subscription {
    pub rule: usize,
    pub id: String,
    pub publisher: AgentRefView,
    pub reader: AgentRefView,
    pub projection: String,
    pub cursor: u64,
    pub closed: bool,
    pub updates: Vec<FeedUpdate>,
}
pub(super) fn validate(d: &Definition) -> Result<(), Error> {
    for (i, f) in d.feeds.iter().enumerate() {
        for end in [&f.publisher, &f.subscriber] {
            if !d
                .phase(&end.phase)
                .is_some_and(|p| matches!(p.kind, PhaseKind::Agent(_)))
                || end
                    .participant
                    .as_ref()
                    .is_some_and(|r| r.trim().is_empty())
            {
                return Err(Error::Invalid(format!(
                    "invalid activity endpoint {:?}",
                    end.phase
                )));
            }
        }
        if f.publisher == f.subscriber || f.projection.trim().is_empty() || d.feeds[..i].contains(f)
        {
            return Err(Error::Invalid(
                "invalid or repeated activity subscription".into(),
            ));
        }
    }
    Ok(())
}

/// Bind only overlapping assignments, once, when the second endpoint enters.
/// A later traversal can reuse a conversation, but never an earlier cursor.
pub(super) fn bind(
    engine: &Engine,
    l: &Ledger,
    members: &[AgentRefView],
    rules: &[FeedRule],
) -> Result<Vec<Subscription>, Error> {
    let mut result = vec![];
    if rules.is_empty() {
        return Ok(result);
    }
    let agents: Vec<_> = members
        .iter()
        .chain(l.view.agents.iter().filter(|a| {
            l.entered_at(&a.phase, &a.attempt_id)
                .is_some_and(|x| x.completed.is_none())
        }))
        .collect();
    for (rule, f) in rules.iter().enumerate() {
        for from in agents.iter().copied().filter(|a| f.publisher.matches(a)) {
            for to in agents.iter().copied().filter(|a| f.subscriber.matches(a)) {
                if !members.contains(from) && !members.contains(to) {
                    continue;
                }
                let key = serde_json::json!([l.id, from, to, f.projection]);
                let id = format!("{:x}", Sha256::digest(crate::canonical_json(&key)));
                let cursor = if from.term == 1 {
                    0
                } else {
                    // On entry the new spec has not landed. For a peer already
                    // entered, its latest spec marks the term boundary.
                    let mut q = Query::conversation(engine.workspace(), &from.id)
                        .newest_first()
                        .limit(1);
                    if !members.contains(from) {
                        q = q.kinds(&[kinds::SPEC]);
                    }
                    engine
                        .log()
                        .read(&q)?
                        .first()
                        .ok_or_else(|| Error::Invalid("missing feed source".into()))?
                        .position
                };
                result.push(Subscription {
                    rule,
                    id,
                    publisher: from.clone(),
                    reader: to.clone(),
                    projection: f.projection.clone(),
                    cursor,
                    closed: false,
                    updates: vec![],
                });
            }
        }
    }
    Ok(result)
}

fn ended(engine: &Engine, l: &Ledger, a: &AgentRefView) -> Result<bool, Error> {
    if l.entered_at(&a.phase, &a.attempt_id)
        .is_none_or(|x| x.completed.is_some())
    {
        return Ok(true);
    }
    let c = engine.conversation(&a.id)?;
    Ok(c.term != a.term || crate::agents::lifecycle(engine, &c)?.terminal())
}
fn page(
    engine: &Engine,
    s: &Subscription,
    limit: usize,
) -> Result<Vec<syzygy_runtime_storage::Entry>, Error> {
    Ok(engine.log().read(
        &Query::conversation(engine.workspace(), &s.publisher.id)
            .after(s.cursor)
            .kinds(&[kinds::MESSAGE])
            .limit(limit),
    )?)
}
pub(super) fn due(engine: &Engine, l: &Ledger) -> Result<Option<usize>, Error> {
    for (i, s) in l.view.subscriptions.iter().enumerate() {
        if !s.closed
            && (ended(engine, l, &s.reader)?
                || ended(engine, l, &s.publisher)?
                || !page(engine, s, 1)?.is_empty())
        {
            return Ok(Some(i));
        }
    }
    Ok(None)
}

pub fn tool_activity(m: &StoredMessage) -> Option<String> {
    let content = m.message.content();
    if !content.requests().is_empty() {
        return Some(format!(
            "Requested {}",
            content
                .requests()
                .iter()
                .map(|r| r.name())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    content.correlation().map(|c| {
        format!(
            "{} · {}",
            c.tool_name,
            if m.result("ok").and_then(|v| v.as_bool()) == Some(false) {
                "failed"
            } else {
                "returned"
            }
        )
    })
}
pub(super) fn deliver(
    engine: &Engine,
    l: &Ledger,
    def: &Definition,
    i: usize,
    hold: Option<&mut Hold>,
) -> Result<(), Error> {
    const PAGE: usize = 64;
    let s = &l.view.subscriptions[i];
    let mut admission = crate::admission::Admission::default();
    let after = admission.observe(engine, &s.reader.id)?;
    let reader_done = ended(engine, l, &s.reader)?;
    let source_done = ended(engine, l, &s.publisher)?;
    let rows = if reader_done {
        vec![]
    } else {
        page(engine, s, PAGE)?
    };
    let closed = reader_done || (source_done && rows.len() < PAGE);
    let mut updates = vec![];
    let mut inputs = vec![];
    let mut through = s.cursor;
    for row in rows {
        through = row.position;
        let msg = StoredMessage::read(&row)?;
        if msg.source == sources::FEED || (!msg.incoming() && !msg.outgoing()) {
            continue;
        }
        let event = if s.projection == "tool_activity" {
            tool_activity(&msg).map(|text| ProjectedActivity {
                text,
                payload: Value::Null,
            })
        } else {
            def.extension
                .project_activity(&s.projection, &msg)
                .map_err(Error::Invalid)?
        };
        if let Some(ProjectedActivity { text, payload }) =
            event.filter(|e| !e.text.trim().is_empty())
        {
            let id = format!("feed:{}:{through}", s.id);
            let result = serde_json::Map::from_iter([
                ("ok".into(), Value::Bool(true)),
                ("feedKind".into(), json!("agent_activity")),
                ("feedId".into(), json!(s.id)),
                ("eventId".into(), json!(msg.id())),
                ("sourceConversationId".into(), json!(s.publisher.id)),
                ("sourcePhaseAttemptId".into(), json!(s.publisher.attempt_id)),
                ("payload".into(), payload),
            ]);
            let message = incoming_result(&id, &text, sources::FEED, Some(result))?;
            let meta = entries::Meta {
                source: sources::FEED,
                actor: Some(&s.publisher.id),
                wake: true,
                answers: None,
            };
            inputs.push(entries::message(
                &message,
                &serde_json::json!({"subscription":s.id,"position":through}),
                meta,
            )?);
            updates.push(FeedUpdate {
                source_position: through,
                text,
            });
        }
    }
    if through == s.cursor && !closed {
        return Ok(());
    }
    let receipt = Record::Progress {
        subscription: s.id.clone(),
        through,
        updates,
        closed,
    }
    .entry(&format!("{}:{through}:{closed}", s.id));
    super::driver::landed(
        engine,
        &[
            Write {
                conversation: &l.id,
                after: Some(l.newest),
                entries: &[receipt],
            },
            Write {
                conversation: &s.reader.id,
                after: Some(after),
                entries: &inputs,
            },
        ],
        hold,
    )?;
    Ok(())
}

/// Advance subscriptions between model/tool steps, even while another
/// phase's model is still streaming. The normal driver drains any backlog
/// after a race, restart or interruption.
pub(crate) fn publish(engine: &Engine, source: &crate::Conversation) -> Result<(), Error> {
    let Some(b) = crate::Agent::assignment(source).and_then(|s| s.workflow) else {
        return Ok(());
    };
    let initial = Ledger::load(engine, &b.run)?;
    let interested = |s: &Subscription| {
        !s.closed && s.publisher.id == source.id && s.publisher.term == source.term
    };
    if initial.closed() || initial.stopped || !initial.view.subscriptions.iter().any(interested) {
        return Ok(());
    }
    let Ok((def, _)) = super::ledger::definition(engine, &initial)? else {
        return Ok(());
    };
    for (i, _) in initial
        .view
        .subscriptions
        .iter()
        .enumerate()
        .filter(|(_, s)| interested(s))
    {
        let l = Ledger::load(engine, &b.run)?;
        if l.closed() || l.stopped {
            break;
        }
        if l.view.subscriptions.get(i).is_some_and(interested) {
            // Errors in a projection are handled by the run driver. A
            // publisher must never repeat a committed tool because of them.
            if let Err(e) = deliver(engine, &l, &def, i, None)
                && !matches!(e, Error::Invalid(_))
            {
                return Err(e);
            }
        }
    }
    Ok(())
}
