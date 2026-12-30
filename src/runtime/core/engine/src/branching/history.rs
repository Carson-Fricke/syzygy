use crate::{
    Engine, Error, StoredMessage,
    context::Order,
    entries::kinds,
    read::{self, Event, Fact, RequestOutcome},
    state::State,
};
use std::{collections::HashSet, sync::Arc};
use syzygy_runtime_contracts::{
    MessageDirection,
    session::{MessageContent, SessionMessage, ToolRequest},
};
use syzygy_runtime_storage::{Entry, Query};

type InheritedView = (Vec<Vec<Event>>, Vec<StoredMessage>);

fn events(segments: Vec<Vec<Entry>>) -> Vec<Vec<Event>> {
    segments
        .into_iter()
        .map(|rows| rows.into_iter().map(Event::read).collect())
        .collect()
}
impl Engine {
    /// Each segment keeps its own position and invocation space. Accounting and
    /// incremental consumers should continue to read the branch's local events.
    pub fn inherited_events(&self, id: &str) -> Result<Vec<Vec<Event>>, Error> {
        Ok(events(self.inherited_segments(id)?))
    }

    fn inherited_segments(&self, id: &str) -> Result<Vec<Vec<Entry>>, Error> {
        match self.conversation(id)?.relationship()? {
            Some(super::Parent::Fork {
                conversation,
                through,
            }) => self.segments((conversation, through)),
            _ => Ok(vec![]),
        }
    }

    /// Project the transcript and model context from the same historical cut.
    pub fn inherited_view(&self, id: &str) -> Result<InheritedView, Error> {
        let segments = self.inherited_segments(id)?;
        let context = Self::project_prefix(&segments)?;
        Ok((events(segments), context))
    }

    /// Validate and replay the same boundary. Only a cut exactly at a committed
    /// update gets a text-only last reply. Earlier calls keep their results.
    /// This changes the private read buffer, never the source log.
    pub(super) fn branch_rows(&self, id: &str, through: u64) -> Result<Vec<Entry>, Error> {
        let mut rows = self
            .log()
            .read(&Query::conversation(self.workspace(), id).before(through.saturating_add(1)))?;
        if let [.., message, end] = rows.as_mut_slice()
            && end.position == through
            && end.kind == kinds::MODEL_END
            && message.kind == kinds::MESSAGE
            && let Some(Fact::RequestEnded(request)) = read::decode(end)?
            && request.outcome == RequestOutcome::Completed
            && request.reply.as_ref() == Some(&message.id)
            && let Some(Fact::Reply(reply)) = read::decode(message)?
            && reply.invocation == request.invocation
            && reply.update_fork_position() == Some(through)
        {
            // Preserve the request identity for the transcript. In particular,
            // never replay native provider data containing the omitted calls.
            let content = &mut message.body["message"]["content"];
            content["requests"] = serde_json::json!([]);
            if let Some(fields) = content["result"].as_object_mut() {
                fields.retain(|key, _| matches!(key.as_str(), "invocation" | "profile" | "reply"));
            }
        }
        Ok(rows)
    }

    fn segments(&self, mut cut: (String, u64)) -> Result<Vec<Vec<Entry>>, Error> {
        let mut visited = HashSet::new();
        let mut segments = vec![];
        loop {
            let (id, through) = cut;
            if !visited.insert(id.clone()) {
                return Err(Error::Invalid("cycle in fork history".into()));
            }
            let entries = self.branch_rows(&id, through)?;
            if entries.last().is_none_or(|row| row.position != through) {
                return Err(Error::NotFound(format!("fork boundary {id} at {through}")));
            }
            let previous = super::history_source(&entries[0])?;
            segments.push(entries);
            let Some(previous) = previous else { break };
            cut = previous;
        }
        segments.reverse();
        Ok(segments)
    }

    pub(crate) fn prefix_messages(
        &self,
        origin: (String, u64),
    ) -> Result<crate::projection::Prefix, Error> {
        let rev = self
            .log()
            .revision(self.workspace(), &origin.0)?
            .ok_or_else(|| {
                Error::NotFound(format!("fork boundary {} at {}", origin.0, origin.1))
            })?;
        let key = (origin.0.clone(), origin.1, rev.generation);
        let cache = &self.0.views.prefixes;
        let messages = match cache.take(&key) {
            Some(cached) => cached,
            None => Self::project_prefix(&self.segments(origin)?)?.into(),
        };
        cache.put(key, messages.clone());
        Ok(messages)
    }

    fn project_prefix(segments: &[Vec<Entry>]) -> Result<Vec<StoredMessage>, Error> {
        let mut messages = vec![];
        for (index, rows) in segments.iter().enumerate() {
            let mut state = State::default();
            for row in rows {
                state.apply(row)?;
            }
            state.prefix = std::sync::OnceLock::from(crate::projection::Prefix::from(
                std::mem::take(&mut messages),
            ));
            let order = Order::new(&state);
            // Only summaries committed by this cut are eligible. Preserve the
            // exact retained evidence and never restore provider continuation.
            let checkpoint = state.checkpoints.last();
            let mut view: Vec<_> = state
                .messages
                .iter()
                .filter(|m| checkpoint.is_none_or(|cp| cp.keeps(m, &order)))
                .filter(|m| m.message.direction() != MessageDirection::Instruction)
                .collect();
            view.sort_by_key(|m| order.key(m));
            if let Some(cp) = checkpoint {
                let source = crate::entries::sources::MODEL;
                let content = MessageContent::new(cp.summary.clone(), source, None, None, vec![])?;
                messages.push(StoredMessage {
                    message: SessionMessage::new(
                        format!("fork_summary_{index}"),
                        MessageDirection::Outgoing,
                        Arc::new(content),
                        0,
                    )?,
                    wake: false,
                    answers: None,
                    source: source.into(),
                    actor: None,
                    data: serde_json::Value::Null,
                });
            }
            messages.extend(
                state
                    .prefix()
                    .iter()
                    .filter(|m| checkpoint.is_none_or(|cp| cp.keeps(m, &order)))
                    .cloned(),
            );
            for message in view {
                messages.push(historical(message, index)?);
            }
            if !state.awaited.is_empty() {
                let source = crate::entries::sources::RUNTIME;
                let note = MessageContent::new(
                    "Pending subagents belong to the source chat. Their results will only be delivered there.",
                    source,
                    None,
                    None,
                    vec![],
                )?;
                messages.push(StoredMessage {
                    message: SessionMessage::new(
                        format!("fork_notice_{index}"),
                        MessageDirection::Incoming,
                        Arc::new(note),
                        0,
                    )?,
                    wake: false,
                    answers: None,
                    source: source.into(),
                    actor: None,
                    data: serde_json::Value::Null,
                });
            }
        }
        Ok(messages)
    }
}

// Qualify both sides of a tool correlation. Only the conversation's own
// instructions, pending work and provider continuation carry authority.
fn historical(message: &StoredMessage, index: usize) -> Result<StoredMessage, Error> {
    let qualify = |id: &str| format!("history_{index}_{id}");
    let content = message.message.content();
    let mut correlation = content.correlation().cloned();
    if let Some(link) = &mut correlation {
        link.request_message_id = qualify(&link.request_message_id);
        link.request_id = qualify(&link.request_id);
    }
    let requests = content
        .requests()
        .iter()
        .map(|call| {
            ToolRequest::new(qualify(call.id()), call.name(), call.arguments())
                .map(|r| r.with_assignment(call.assignment()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut result = content.result().cloned();
    if let Some(fields) = &mut result {
        for key in [
            "native",
            "invocation",
            "reasoning",
            "reply",
            "profile",
            "provider_continuation",
        ] {
            fields.remove(key);
        }
    }
    let content = MessageContent::new(
        content.text(),
        content.source(),
        correlation,
        result,
        requests,
    )?;
    let historical = SessionMessage::new(
        qualify(message.id()),
        message.message.direction(),
        Arc::new(content),
        0,
    )?;
    Ok(StoredMessage {
        message: historical,
        wake: false,
        answers: None,
        source: message.source.clone(),
        actor: message.actor.clone(),
        // Opaque assignments need their original route to stay encrypted.
        // Copy no other host metadata or authority from the source chat.
        data: if message.encrypted_assignment().is_some() {
            serde_json::json!({"agent_route":message.agent_route()})
        } else {
            serde_json::Value::Null
        },
    })
}
