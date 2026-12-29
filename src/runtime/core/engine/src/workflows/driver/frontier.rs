//! Derive the next runnable step from the persisted workflow ledger.
use super::*;

/// What the driver does next.
pub(super) enum Step {
    Feed(Arc<Definition>, usize),
    Ended(Ended),
    /// A bare cancel control: cancel the subtree properly.
    Cancel,
    Block(String),
    /// The run can go on again: lift its block.
    Unblock,
    /// Close an agent whose phase attempt completed, such as a participant.
    Close(String),
    Fail(String),
    Finish {
        phase: String,
        outcome: Outcome,
        output: Value,
        source: Option<String>,
    },
    Enter {
        definition: Arc<Definition>,
        phase: String,
        position: Position,
    },
    /// Run a deterministic phase that has not run, or a replay-safe one a
    /// crash cut off.
    Rerun {
        definition: Arc<Definition>,
        phase: String,
        attempt: u64,
        position: Position,
    },
}

fn plan(engine: &Engine, ledger: &Ledger) -> Result<Step, Error> {
    let ended = |ended| Ok(Step::Ended(ended));
    let closed = match ledger.ended {
        Some(Lifecycle::Cancelled) => Some(Ended::Cancelled),
        Some(_) => Some(Ended::Completed),
        None if ledger.finished.is_some() => Some(Ended::Completed),
        None if ledger.cancel => return Ok(Step::Cancel),
        None => None,
    };
    if let Some(closed) = closed {
        // A run that ended leaves nothing open, even after a crash.
        for child in children(engine, &ledger.id)? {
            if !lifecycle(engine, &child)?.terminal() {
                return Ok(Step::Close(child.id));
            }
        }
        return ended(closed);
    }
    if ledger.launch.is_none() {
        return ended(Ended::Idle);
    }
    let block = |reason: String| {
        Ok(if ledger.blocked.as_deref() == Some(reason.as_str()) {
            Step::Ended(Ended::Blocked)
        } else {
            Step::Block(reason)
        })
    };
    let (definition, topology) = match definition(engine, ledger)? {
        Ok(found) => found,
        Err(reason) => return block(reason),
    };
    if !ledger.started {
        return ended(Ended::Idle);
    }
    if !ledger.stopped
        && let Some(i) = crate::workflows::feeds::due(engine, ledger)?
    {
        return Ok(Step::Feed(definition, i));
    }
    for child in children(engine, &ledger.id)? {
        let Some(binding) = Agent::assignment(&child).and_then(|spec| spec.workflow) else {
            continue;
        };
        let over = binding.run == ledger.id
            && ledger
                .completed_attempt(&binding.phase, binding.attempt)
                .is_some();
        if over && !lifecycle(engine, &child)?.terminal() {
            return Ok(Step::Close(child.id));
        }
    }
    let fail = |reason: String| Ok(Step::Fail(reason));
    for entered in &ledger.entered {
        let (Some(agent), Some(handle)) = (&entered.agent, &entered.handle) else {
            continue;
        };
        let Some(status) = ledger.returns.get(handle) else {
            continue;
        };
        if *status != Some(Lifecycle::Completed)
            && ledger
                .completed_attempt(&entered.phase, entered.attempt)
                .is_none()
        {
            return fail(format!(
                "phase {:?} attempt {} ended without a completion: its agent {agent} {}",
                entered.phase,
                entered.attempt,
                status.map_or("", Lifecycle::as_str)
            ));
        }
    }
    let graph = match ledger.graph(&topology) {
        Ok(graph) => graph,
        Err(reason) => return fail(reason),
    };
    if ledger.stopped {
        return ended(Ended::Stopped);
    }
    let mut waiting = false;
    for (name, position) in &graph.positions {
        let Some(phase) = definition.phase(name) else {
            return fail(format!("phase {name:?} is not declared"));
        };
        let replay_safe = match &phase.kind {
            PhaseKind::Terminal(outcome) => {
                if graph.terminal_ready {
                    // What reached it: one input's value, or each port's.
                    let mut values = position
                        .inputs
                        .iter()
                        .map(|(port, &sequence)| (port.clone(), ledger.value(sequence)));
                    let output = match (values.next(), position.inputs.len()) {
                        (Some((_, value)), 1) => value,
                        (first, _) => Value::Object(first.into_iter().chain(values).collect()),
                    };
                    return Ok(Step::Finish {
                        phase: name.clone(),
                        outcome: *outcome,
                        output,
                        source: position.source.clone(),
                    });
                }
                continue;
            }
            PhaseKind::Agent(_) => None,
            PhaseKind::Deterministic { replay_safe } => Some(*replay_safe),
        };
        let Some(entered) = ledger.entered_at(name, &position.attempt_id) else {
            return Ok(Step::Enter {
                definition,
                phase: name.clone(),
                position: position.clone(),
            });
        };
        match replay_safe {
            None => waiting = true,
            Some(replay_safe) => {
                let invoked = ledger
                    .invoked
                    .contains(&(entered.phase.clone(), entered.attempt));
                if !invoked || replay_safe {
                    return Ok(Step::Rerun {
                        definition,
                        phase: name.clone(),
                        attempt: entered.attempt,
                        position: position.clone(),
                    });
                }
                return block(format!(
                    "phase {name:?} attempt {} was invoked but its outcome is unknown; it is never run again",
                    entered.attempt
                ));
            }
        }
    }
    ended(if waiting { Ended::Waiting } else { Ended::Idle })
}

/// The driver's next step, lifting a block once the run can go on again.
pub(super) fn next(engine: &Engine, ledger: &Ledger) -> Result<Step, Error> {
    let step = plan(engine, ledger)?;
    let blocking = matches!(step, Step::Block(_) | Step::Ended(Ended::Blocked));
    if ledger.blocked.is_some() && !ledger.closed() && !blocking {
        return Ok(Step::Unblock);
    }
    Ok(step)
}
