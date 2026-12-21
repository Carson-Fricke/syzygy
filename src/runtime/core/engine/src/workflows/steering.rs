//! Steering a run: the next epoch, and the message its active phase agents
//! take as operator input.

use std::{collections::BTreeSet, sync::Arc};

use serde_json::{Map, Value, json};
use syzygy_runtime_contracts::{
    MessageDirection,
    session::{MessageContent, SessionMessage},
};
use syzygy_runtime_storage::{LogError, NewEntry, Write};

use super::{driver::landed, ledger::Ledger};
use crate::{
    Agent, Append, Delivery, Engine, Error, Kind,
    agents::{children, lifecycle},
    entries::{self, Meta, sources},
    turn::blank,
};

/// A steering message for a run: the operator's text, under the id the host
/// gave the message.
#[derive(Clone, Debug, PartialEq)]
pub struct Steering {
    pub id: String,
    pub text: String,
    pub data: Value,
    pub actor: Option<String>,
}

struct SteeringAppend {
    run: String,
    after: u64,
    agents: Vec<String>,
    control: NewEntry,
    copy: NewEntry,
}

impl SteeringAppend {
    fn add_to<'a>(&'a self, writes: &mut Vec<Write<'a>>) {
        writes.push(Write {
            conversation: &self.run,
            after: Some(self.after),
            entries: std::slice::from_ref(&self.control),
        });
        writes.extend(self.agents.iter().map(|agent| Write {
            conversation: agent,
            after: None,
            entries: std::slice::from_ref(&self.copy),
        }));
    }
}

/// Preserve the same message identity and attribution for immediate and
/// deferred steering. Only the receiving conversation owns the input.
pub(super) fn steering_entry(
    run: &str,
    epoch: u64,
    steering: &Steering,
) -> Result<NewEntry, Error> {
    let mut result = Map::new();
    result.insert(
        "steering".into(),
        json!({"run": run, "epoch": epoch, "message": steering.id}),
    );
    let content = MessageContent::new(
        steering.text.as_str(),
        sources::OPERATOR,
        None,
        Some(result),
        Vec::new(),
    )?;
    let message = SessionMessage::new(
        format!("steer:{run}:{epoch}"),
        MessageDirection::Incoming,
        Arc::new(content),
        0,
    )?;
    let meta = Meta {
        source: sources::OPERATOR,
        actor: steering.actor.as_deref(),
        wake: true,
        answers: None,
    };
    entries::message(&message, &steering.data, meta)
}

impl Engine {
    /// Deliver operator input and all the steering it requests in one
    /// append. An epoch the caller did not see rejects the entire delivery.
    pub fn deliver_and_steer(
        &self,
        conversation: &str,
        delivery: Delivery,
        runs: &[(String, u64)],
        data: Value,
    ) -> Result<crate::Delivered, Error> {
        if runs.is_empty() {
            return self.deliver(conversation, delivery);
        }
        if self.conversation(conversation)?.kind != Kind::Chat
            || delivery.source != sources::OPERATOR
            || delivery.message.direction() != MessageDirection::Incoming
            || blank(delivery.message.content().text())
        {
            return Err(Error::Invalid(
                "steering requires operator input at a chat".into(),
            ));
        }
        let steering = Steering {
            id: delivery.message.message_id().to_owned(),
            text: delivery.message.content().text().to_owned(),
            actor: delivery.actor.clone(),
            data,
        };
        let root = Append::delivery(conversation, &delivery)?;
        loop {
            let mut targets = BTreeSet::new();
            let mut appends = Vec::new();
            for (run, epoch) in runs {
                let ledger = Ledger::load(self, run)?;
                if !targets.insert(run)
                    || ledger
                        .launch
                        .as_ref()
                        .is_none_or(|launch| launch.chat != conversation)
                {
                    return Err(Error::Invalid(
                        "invalid steering targets for this chat".into(),
                    ));
                }
                if ledger.steering.iter().any(|(_, id)| id == &steering.id) {
                    continue;
                }
                if ledger.closed() || ledger.epoch != *epoch {
                    return Err(Error::Invalid(format!(
                        "workflow {run} is closed or its steering epoch changed"
                    )));
                }
                appends.push(self.steering_append(&ledger, &steering)?);
            }
            let mut writes = vec![Write {
                conversation,
                after: None,
                entries: &root.entries,
            }];
            for append in &appends {
                append.add_to(&mut writes);
            }
            match self.log().append(self.workspace(), &writes) {
                Ok(rows) => {
                    return Ok(crate::Delivered {
                        position: rows[0].position,
                        new: rows[0].new,
                    });
                }
                Err(LogError::Stale) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Steer a run: record the next epoch and deliver the steering message
    /// to its active phase agents, which take it as operator input. Steering
    /// cancels nothing already submitted. The same message id again joins
    /// the first. Returns the run's new epoch.
    pub fn steer_workflow(&self, run: &str, steering: Steering) -> Result<u64, Error> {
        if steering.id.trim().is_empty() || steering.text.trim().is_empty() {
            return Err(Error::Invalid(
                "steering needs a message id and text".into(),
            ));
        }
        loop {
            let ledger = self.open_run(run, "steered")?;
            if let Some((epoch, _)) = ledger
                .steering
                .iter()
                .find(|(_, message)| *message == steering.id)
            {
                return Ok(*epoch);
            }
            let append = self.steering_append(&ledger, &steering)?;
            let mut writes = Vec::new();
            append.add_to(&mut writes);
            if landed(self, &writes, None)? {
                return Ok(ledger.epoch + 1);
            }
        }
    }

    fn steering_append(
        &self,
        ledger: &Ledger,
        steering: &Steering,
    ) -> Result<SteeringAppend, Error> {
        let run = ledger.id.as_str();
        let epoch = ledger.epoch + 1;
        let mut agents = Vec::new();
        for child in children(self, run)? {
            let Some(binding) = Agent::assignment(&child).and_then(|spec| spec.workflow) else {
                continue;
            };
            let open = binding.run == run
                && ledger
                    .completed_attempt(&binding.phase, binding.attempt)
                    .is_none()
                && !lifecycle(self, &child)?.terminal();
            if open {
                agents.push(child.id);
            }
        }
        let mut detail = json!({"message": steering.id, "agents": agents});
        if agents.is_empty() {
            detail["text"] = steering.text.clone().into();
            detail["actor"] = steering.actor.clone().into();
        }
        if !steering.data.is_null() {
            detail["data"] = steering.data.clone();
        }
        let control = entries::control(
            &format!("steer:{epoch}"),
            "steer",
            json!({"action": "steer", "epoch": epoch, "detail": detail}),
        );
        Ok(SteeringAppend {
            run: ledger.id.clone(),
            after: ledger.newest,
            agents,
            control,
            copy: steering_entry(run, epoch, steering)?,
        })
    }
}
