//! Messages between agents, and who may send one to whom.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use syzygy_runtime_contracts::{
    MessageDirection,
    session::{MessageContent, SessionMessage},
};
use syzygy_runtime_storage::{LogError, Query};

use super::{AgentMessage, Binding, lifecycle};
use crate::{
    Agent, Engine, Error,
    admission::Admission,
    canonical_json,
    entries::{self, Meta, sources},
    read::{self, Fact},
};

/// The input position the model request `invocation` covered.
pub(crate) fn covered_by(
    engine: &Engine,
    conversation: &str,
    invocation: &str,
) -> Result<Option<u64>, Error> {
    let id = entries::ids::model(invocation);
    let here = Query::conversation(engine.workspace(), conversation);
    let found = engine.log().read(&here.ids(&[&id]))?;
    Ok(
        match found.first().map(read::decode).transpose()?.flatten() {
            Some(Fact::RequestStarted(start)) => Some(start.through),
            _ => None,
        },
    )
}

/// The steering epoch an agent's work stands on: that of the newest steering
/// copy it had received by `through` (or at all), else the epoch it was
/// spawned at.
pub(crate) fn epoch_seen(
    engine: &Engine,
    agent: &str,
    binding: &Binding,
    current: u64,
    through: Option<u64>,
) -> Result<u64, Error> {
    if current <= binding.epoch {
        return Ok(binding.epoch);
    }
    let ids: Vec<String> = (binding.epoch + 1..=current)
        .map(|epoch| format!("steer:{}:{epoch}", binding.run))
        .collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let here = Query::conversation(engine.workspace(), agent);
    let seen = engine
        .log()
        .read(&here.ids(&ids))?
        .iter()
        .filter(|entry| through.is_none_or(|through| entry.position <= through))
        .filter_map(|entry| entry.id.rsplit(':').next()?.parse::<u64>().ok())
        .max();
    Ok(seen.unwrap_or(binding.epoch).max(binding.epoch))
}

/// Deliver an agent message after checking FCA's rules: the recipient is
/// among the sender's declared targets, shares its parent, phase attempt and
/// phase owner, and has not ended; a phase agent's attempt is still current
/// and the run's steering has not moved past what the sender saw.
pub(crate) fn send_message(
    engine: &Engine,
    from: &str,
    to: Option<&str>,
    message: AgentMessage,
    through: Option<u64>,
) -> Result<String, Error> {
    let invalid = |message: &str| Error::Invalid(message.to_owned());
    if message.text.trim().is_empty() {
        return Err(invalid("an agent message needs text"));
    }
    if !(message.payload.is_null() || message.payload.is_object()) {
        return Err(invalid("an agent message payload is a JSON object"));
    }
    let mut route = message_route(engine, from, to, through)?;
    let key = message
        .key
        .map_or_else(|| json!([message.text, message.payload]), Value::from);
    let identity = json!([from, route.to, route.attempt, route.epoch, key]);
    let id = format!(
        "agent-message:{:x}",
        Sha256::digest(canonical_json(&identity))
    );
    let mut result = Map::new();
    result.insert("ok".into(), true.into());
    result.insert("messageId".into(), id.clone().into());
    result.insert("payload".into(), message.payload);
    let content =
        MessageContent::new(message.text, sources::AGENT, None, Some(result), Vec::new())?;
    let message =
        SessionMessage::new(id.clone(), MessageDirection::Incoming, Arc::new(content), 0)?;
    let meta = Meta {
        source: sources::AGENT,
        actor: Some(from),
        wake: true,
        answers: None,
    };
    let entry = entries::message(&message, &Value::Null, meta)?;
    loop {
        if let Some((run, attempt_id)) = &route.scope {
            use crate::workflows::{MessageLink, graph::Record};
            route.admission.record(
                run.clone(),
                Record::Message(MessageLink {
                    from: from.into(),
                    to: route.to.clone(),
                    attempt_id: attempt_id.clone(),
                    message: id.clone(),
                })
                .entry(&id),
            );
        }
        match route
            .admission
            .append(engine, &route.to, std::slice::from_ref(&entry))
        {
            Ok(_) => return Ok(id),
            Err(LogError::Stale) => {
                // Ordinary concurrent output can move a participant's log.
                // Retry the same route only, never retarget an old message.
                let next = message_route(engine, from, Some(&route.to), through)?;
                if next.terms != route.terms
                    || next.attempt != route.attempt
                    || next.epoch != route.epoch
                {
                    return Err(invalid("agent message scope changed during delivery"));
                }
                route = next;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

struct MessageRoute {
    scope: Option<(String, String)>,
    to: String,
    terms: (u64, u64),
    attempt: Option<String>,
    epoch: u64,
    admission: Admission,
}

fn message_route(
    engine: &Engine,
    from: &str,
    to: Option<&str>,
    through: Option<u64>,
) -> Result<MessageRoute, Error> {
    let invalid = |message: &str| Error::Invalid(message.to_owned());
    let mut admission = Admission::default();
    admission.observe(engine, from)?;
    let sender = engine.conversation(from)?;
    let Some(spec) = Agent::assignment(&sender) else {
        return Err(invalid("only an agent sends agent messages"));
    };
    if lifecycle(engine, &sender)?.terminal() {
        return Err(invalid("the sender has ended"));
    }
    let Some(first) = spec.message_targets.first() else {
        return Err(invalid("agent messaging requires declared recipients"));
    };
    let to = to.unwrap_or(first);
    if !spec.message_targets.iter().any(|target| target == to) {
        return Err(invalid(
            "the recipient is outside the sender's message routes",
        ));
    }
    let outside = || invalid("the recipient is outside the sender's phase attempt");
    admission.observe(engine, to).map_err(|error| match error {
        Error::NotFound(_) => outside(),
        error => error,
    })?;
    let recipient = match engine.conversation(to) {
        Ok(recipient) => recipient,
        Err(Error::NotFound(_)) => return Err(outside()),
        Err(error) => return Err(error),
    };
    let Some(theirs) = Agent::assignment(&recipient) else {
        return Err(outside());
    };
    let attempt = |spec: &Agent| {
        let binding = spec.workflow.as_ref()?;
        Some(format!(
            "{}:{}:{}",
            binding.run, binding.phase, binding.attempt
        ))
    };
    // Phase participants talk only within their phase owner's group: the
    // owner and the participants that name it.
    let group = |spec: &Agent, id: &str| spec.owner.clone().unwrap_or_else(|| id.to_owned());
    let grouped = spec.owner.is_some() || theirs.owner.is_some();
    if recipient.parent != sender.parent
        || attempt(&theirs) != attempt(&spec)
        || (grouped && group(&theirs, to) != group(&spec, from))
    {
        return Err(outside());
    }
    let mut epoch = 0;
    if let Some(binding) = &spec.workflow {
        let ledger =
            admission
                .phase(engine, &sender, &spec, binding)
                .map_err(|error| match error {
                    Error::PhaseExpired(message) => Error::Invalid(message),
                    error => error,
                })?;
        let target = theirs.workflow.as_ref().ok_or_else(outside)?;
        if ledger.active_attempt(target).is_none() {
            return Err(outside());
        }
        epoch = epoch_seen(engine, from, binding, ledger.epoch, through)?;
        if epoch != ledger.epoch {
            return Err(invalid("the target phase intent has changed"));
        }
    }
    if lifecycle(engine, &recipient)?.terminal() {
        return Err(invalid("the recipient has ended"));
    }
    Ok(MessageRoute {
        scope: spec
            .workflow
            .as_ref()
            .map(|b| (b.run.clone(), b.attempt_id.clone())),
        to: to.to_owned(),
        terms: (sender.term, recipient.term),
        attempt: attempt(&spec),
        epoch,
        admission,
    })
}
