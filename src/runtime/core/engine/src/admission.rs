//! Admission and the log positions that make a delivery valid. Capture the
//! position before reading a mutable policy. A stale append must decide again
//! from scratch, without carrying an authorization into a new agent term.

use std::collections::BTreeMap;

use syzygy_runtime_storage::{LogError, NewEntry, Query, Write};

use crate::{
    Agent, Binding, Conversation, Delivered, Delivery, Engine, Error, InputKind, Kind, Lifecycle,
    RunState, agents, sources, workflows::Ledger,
};

/// Which phase and steering decision produced a message. A conversation ID
/// alone cannot distinguish a reopened agent from the attempt it used to serve.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PhaseTarget {
    pub chat: String,
    pub run: String,
    pub attempt_id: String,
    pub epoch: u64,
}

fn expired() -> Error {
    Error::PhaseExpired("the target phase attempt has ended".into())
}

fn missing(error: Error) -> Error {
    match error {
        Error::NotFound(_) => expired(),
        error => error,
    }
}

/// Each conversation appears once, even for messages to or from the executor.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Admission {
    positions: BTreeMap<String, u64>,
    receipt: Option<(String, Box<NewEntry>)>,
}

impl Admission {
    pub fn observe(&mut self, engine: &Engine, id: &str) -> Result<u64, Error> {
        if let Some(&position) = self.positions.get(id) {
            return Ok(position);
        }
        let query = Query::conversation(engine.workspace(), id)
            .newest_first()
            .limit(1);
        let position = engine
            .log()
            .read(&query)?
            .first()
            .map(|entry| entry.position)
            .ok_or_else(|| Error::NotFound(format!("conversation {id:?}")))?;
        self.positions.insert(id.to_owned(), position);
        Ok(position)
    }

    pub fn checks(&self) -> impl Iterator<Item = Write<'_>> {
        self.positions.iter().map(|(id, &after)| Write {
            conversation: id,
            after: Some(after),
            entries: &[],
        })
    }

    pub fn record(&mut self, run: String, record: NewEntry) {
        self.receipt = Some((run, Box::new(record)));
    }
    pub fn append(
        &self,
        engine: &Engine,
        id: &str,
        entries: &[NewEntry],
    ) -> Result<Delivered, LogError> {
        let mut writes = vec![];
        if let Some((run, receipt)) = &self.receipt {
            writes.push(Write {
                conversation: run,
                after: self.positions.get(run).copied(),
                entries: std::slice::from_ref(receipt.as_ref()),
            });
        }
        writes.extend(self.checks().filter(|w| {
            w.conversation != id
                && self
                    .receipt
                    .as_ref()
                    .is_none_or(|(run, _)| run != w.conversation)
        }));
        writes.push(Write {
            conversation: id,
            after: self.positions.get(id).copied(),
            entries,
        });
        let rows = engine.log().append(engine.workspace(), &writes)?;
        // Any pending returns precede the delivered message.
        let row = rows
            .last()
            .ok_or_else(|| LogError::Invalid("the log omitted the delivery position".into()))?;
        Ok(Delivered {
            position: row.position,
            new: row.new,
        })
    }

    pub fn check(
        &mut self,
        engine: &Engine,
        id: &str,
        delivery: &Delivery,
        term: &mut Option<u64>,
    ) -> Result<(), Error> {
        let operator = delivery.source == sources::OPERATOR;
        let phase = delivery.phase.as_ref();
        let scoped = operator || phase.is_some() || term.is_some();
        let scope_error = |error| {
            if phase.is_some() {
                missing(error)
            } else {
                error
            }
        };
        if scoped || !delivery.expected.is_empty() {
            self.observe(engine, id).map_err(scope_error)?;
        }
        let target = engine.conversation(id).map_err(scope_error)?;
        if !scoped {
            return Ok(());
        }
        let rejected = || Error::InputRejected(format!("sub-agent {id} is not accepting input"));
        if target.kind != Kind::Agent {
            if phase.is_some() {
                return Err(expired());
            }
            if term.is_some() {
                return Err(rejected());
            }
            return match target.kind {
                Kind::Workflow => Err(Error::Invalid(format!(
                    "workflow run {id} takes steering, not operator input"
                ))),
                _ => Ok(()),
            };
        }
        if *term.get_or_insert(target.term) != target.term {
            return Err(if phase.is_some() {
                expired()
            } else {
                rejected()
            });
        }
        let spec = engine.agent(&target.id).map_err(missing)?;
        let status = spec.status;
        if let Some(scope) = phase {
            let binding = spec.workflow.as_ref().ok_or_else(expired)?;
            if status.terminal()
                || binding.run != scope.run
                || scope.attempt_id.is_empty()
                || binding.attempt_id != scope.attempt_id
                || target.parent.as_ref() != Some(&scope.run)
                || !in_chat(engine, &scope.run, &scope.chat).map_err(missing)?
            {
                return Err(expired());
            }
            let current = self.phase(engine, &target, &spec, binding)?;
            if current.state() != RunState::Running {
                return Err(expired());
            }
            if current.epoch != scope.epoch {
                return Err(Error::PhaseExpired(
                    "the target phase intent has changed".into(),
                ));
            }
        }
        if operator {
            // Joining a committed answer does not require an open question.
            // The log still checks the full entry for identity conflicts.
            let here = Query::conversation(engine.workspace(), id);
            if !engine
                .log()
                .read(&here.ids(&[delivery.message.message_id()]))?
                .is_empty()
            {
                return Ok(());
            }
            let allowed = if phase.is_some() {
                // The stricter producer scope was checked above.
                operator_allowed(engine, &target, &spec)
            } else {
                self.accepts(engine, &target, &spec)?
            };
            if !allowed {
                return Err(rejected());
            }
            if let Some(scope) = &spec.workflow {
                let key = serde_json::json!([id, delivery.message.message_id()]);
                self.record(
                    scope.run.clone(),
                    crate::workflows::graph::Record::Answer {
                        agent: id.into(),
                        attempt_id: scope.attempt_id.clone(),
                        text: delivery.message.content().text().to_owned(),
                    }
                    .entry(&key.to_string()),
                );
            }
        }
        Ok(())
    }

    /// The operator policy shared by agent views and delivery. A host may
    /// further restrict an open agent, never reopen one or its phase.
    pub fn accepts(
        &mut self,
        engine: &Engine,
        target: &Conversation,
        spec: &Agent,
    ) -> Result<bool, Error> {
        if !operator_allowed(engine, target, spec) {
            return Ok(false);
        }
        if let Some(binding) = &spec.workflow {
            match self.phase(engine, target, spec, binding) {
                Ok(_) => {}
                Err(Error::PhaseExpired(_)) => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }

    /// Check the receiver against the executor named by the ledger, including
    /// its current binding and lifecycle. A helper may be nested below a
    /// participant. Only direct participants have an explicit owner.
    pub fn phase(
        &mut self,
        engine: &Engine,
        target: &Conversation,
        spec: &Agent,
        binding: &Binding,
    ) -> Result<std::sync::Arc<Ledger>, Error> {
        let ledger = Ledger::load(engine, &binding.run).map_err(missing)?;
        self.positions
            .entry(binding.run.clone())
            .or_insert(ledger.newest);
        let entered = ledger.active_attempt(binding).ok_or_else(expired)?;
        let owner = entered.agent.as_deref().ok_or_else(expired)?;
        if binding.executor != (owner == target.id)
            || ((binding.executor || spec.owner.is_some())
                && target.parent.as_ref() != Some(&binding.run))
            || spec.owner.as_deref().is_some_and(|id| id != owner)
            || (target.parent.as_ref() == Some(&binding.run)
                && !binding.executor
                && spec.owner.is_none())
        {
            return Err(expired());
        }
        if !binding.executor {
            self.observe(engine, owner).map_err(missing)?;
            let executor = engine.conversation(owner).map_err(missing)?;
            let root = Agent::assignment(&executor)
                .and_then(|s| s.workflow)
                .ok_or_else(expired)?;
            if !root.executor
                || executor.parent.as_ref() != Some(&binding.run)
                || root.phase != binding.phase
                || root.attempt != binding.attempt
                || ledger.active_attempt(&root).is_none()
                || agents::lifecycle(engine, &executor)?.terminal()
            {
                return Err(expired());
            }
        }
        Ok(ledger)
    }
}

fn operator_allowed(engine: &Engine, target: &Conversation, spec: &Agent) -> bool {
    !spec.status.terminal()
        && (spec.config.spec().input == InputKind::Conversation
            || spec.status == Lifecycle::NeedsInput)
        && engine.host().accepts_input(target, true)
}

fn in_chat(engine: &Engine, run: &str, chat: &str) -> Result<bool, Error> {
    // Parent links are immutable, including on agent rebind.
    let mut current = engine.conversation(run)?;
    while let Some(parent) = current.parent {
        current = engine.conversation(&parent)?;
    }
    Ok(current.kind == Kind::Chat && current.id == chat)
}
