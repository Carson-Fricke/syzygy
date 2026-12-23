use crate::{Engine, Error, StoredMessage, context::Order, read::Event, state::State};
use std::{collections::HashSet, sync::Arc};
use syzygy_runtime_contracts::{
    MessageDirection,
    session::{MessageContent, SessionMessage, ToolRequest},
};
use syzygy_runtime_storage::{Entry, Query};

impl Engine {
    /// Each segment keeps its own position and invocation space. Accounting and
    /// incremental consumers should continue to read the branch's local events.
    pub fn inherited_events(&self, id: &str) -> Result<Vec<Vec<Event>>, Error> {
        let Some(super::Parent::Fork {
            conversation,
            through,
        }) = self.conversation(id)?.relationship()?
        else {
            return Ok(vec![]);
        };
        Ok(self
            .segments((conversation, through))?
            .into_iter()
            .map(|rows| rows.into_iter().map(Event::read).collect())
            .collect())
    }

    fn segments(&self, mut cut: (String, u64)) -> Result<Vec<Vec<Entry>>, Error> {
        let mut visited = HashSet::new();
        let mut segments = vec![];
        loop {
            let (id, through) = cut;
            if !visited.insert(id.clone()) {
                return Err(Error::Invalid("cycle in fork history".into()));
            }
            let entries = self.log().read(
                &Query::conversation(self.workspace(), &id).before(through.saturating_add(1)),
            )?;
            if entries.last().is_none_or(|row| row.position != through) {
                return Err(Error::NotFound(format!("fork boundary {id} at {through}")));
            }
            let previous = super::origin(&entries[0].metadata)?;
            segments.push(entries);
            let Some(previous) = previous else { break };
            cut = previous;
        }
        segments.reverse();
        Ok(segments)
    }

    pub fn inherited_context(&self, id: &str) -> Result<Vec<StoredMessage>, Error> {
        match self.conversation(id)?.relationship()? {
            Some(super::Parent::Fork {
                conversation,
                through,
            }) => self.prefix_messages((conversation, through)),
            _ => Ok(vec![]),
        }
    }

    pub(crate) fn prefix_messages(
        &self,
        origin: (String, u64),
    ) -> Result<Vec<StoredMessage>, Error> {
        let mut messages = vec![];
        for (index, rows) in self.segments(origin)?.into_iter().enumerate() {
            let mut state = State::default();
            for row in &rows {
                state.apply(row)?;
            }
            state.prefix = std::mem::take(&mut messages);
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
                    .prefix
                    .iter()
                    .filter(|m| checkpoint.is_none_or(|cp| cp.keeps(m, &order)))
                    .cloned(),
            );
            for message in view {
                messages.push(historical(message, index)?);
            }
            if state.awaited.iter().any(|a| !a.answered) {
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
        .map(|call| ToolRequest::new(qualify(call.id()), call.name(), call.arguments()))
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
        data: serde_json::Value::Null,
    })
}
