//! Validate and commit deterministic and agent completions against the same ledger.
use super::*;

/// Run a deterministic phase through the extension and record its checked
/// completion; a failure or an invalid completion fails the run.
pub(super) fn execute(
    engine: &Engine,
    run: &str,
    definition: &Definition,
    phase: &Phase,
    input: &PhaseInput,
    hold: &mut Hold,
) -> Result<(), Error> {
    ensure_held(hold)?;
    let executed = definition.extension.execute(input);
    ensure_held(hold)?;
    let ledger = Ledger::load(engine, run)?;
    if ledger.closed() {
        return Ok(());
    }
    let fail = |hold: &mut Hold, reason: String| {
        let mut body = Map::new();
        body.insert("phase".into(), phase.name.clone().into());
        body.insert("reason".into(), reason.into());
        finish(engine, run, Lifecycle::Failed, body, Some(hold))
    };
    let completion = match executed {
        Ok(completion) => completion,
        Err(reason) => return fail(hold, format!("phase {:?} failed: {reason}", phase.name)),
    };
    // The effect is never repeated. Revalidate its retained result against
    // the current epoch if steering raced it. A new phase receives any
    // steering that had no live recipient during the computation.
    loop {
        let ledger = Ledger::load(engine, run)?;
        if ledger.closed()
            || ledger
                .completed_attempt(&input.phase, input.attempt)
                .is_some()
        {
            return Ok(());
        }
        let mut current = input.clone();
        if current.epoch != ledger.epoch {
            current.epoch = ledger.epoch;
            current.state = Value::Null;
            current.state = match definition.extension.state(&current) {
                Ok(state) => state,
                Err(reason) => return fail(hold, reason),
            };
        }
        let checked = match check(definition, phase, &current, &completion) {
            Ok(checked) => checked,
            Err(reason) => {
                return fail(
                    hold,
                    format!(
                        "deterministic phase {:?} produced an invalid contract: {reason}",
                        phase.name
                    ),
                );
            }
        };
        let report = match definition.extension.report(&current, &checked) {
            Ok(report) => report,
            Err(reason) => return fail(hold, reason),
        };
        let done = completed(
            &current,
            &current.attempt_id,
            &checked,
            &completion,
            report,
            None,
        );
        let write = Write {
            conversation: run,
            after: Some(ledger.newest),
            entries: &[done],
        };
        ensure_held(hold)?;
        if landed(engine, &[write], Some(hold))? {
            return Ok(());
        }
    }
}

/// The `completed` entry for an accepted completion.
fn completed(
    input: &PhaseInput,
    attempt_id: &str,
    checked: &PhaseCompletion,
    completion: &Value,
    report: Value,
    executor: Option<&str>,
) -> NewEntry {
    let mut body = Map::new();
    body.insert("attempt_id".into(), attempt_id.into());
    body.insert(
        "route".into(),
        checked.route.clone().unwrap_or_default().into(),
    );
    body.insert("output".into(), checked.output.clone());
    body.insert("completion".into(), completion.clone());
    body.insert("report".into(), report);
    body.insert("executor".into(), executor.map_or(Value::Null, Value::from));
    body.insert("epoch".into(), input.epoch.into());
    phase_entry(&input.phase, input.attempt, "completed", body)
}

/// Finish a run: its `finished` entry and end, its outcome for the
/// conversation that launched it, and its still-open children cancelled.
pub(super) fn finish(
    engine: &Engine,
    run: &str,
    end: Lifecycle,
    mut body: Map<String, Value>,
    mut hold: Option<&mut Hold>,
) -> Result<(), Error> {
    body.insert("outcome".into(), end.as_str().into());
    let finished = Value::Object(body);
    let conversation = engine.conversation(run)?;
    loop {
        let ledger = Ledger::load(engine, run)?;
        if ledger.closed() {
            break;
        }
        let own = [
            NewEntry::new(FINISHED, FINISHED, finished.clone()).with("outcome", end.as_str()),
            end_status(&conversation, end, &finished),
        ];
        let delivery = match (definition(engine, &ledger)?, &ledger.launch) {
            (Ok((definition, _)), Some(launch)) => definition
                .extension
                .outcome(run, &launch.input, &finished)
                .map_err(Error::Host)?,
            _ => None,
        };
        let back = agents::return_with_delivery(engine, &conversation, end, &finished, delivery)?;
        let mut writes = vec![Write {
            conversation: run,
            after: Some(ledger.newest),
            entries: &own,
        }];
        if let Some(back) = &back {
            writes.push(Write {
                conversation: &back.conversation,
                after: None,
                entries: &back.entries,
            });
        }
        if let Some(hold) = hold.as_deref_mut() {
            ensure_held(hold)?;
        }
        if landed(engine, &writes, hold.as_deref_mut())? {
            break;
        }
    }
    for child in children(engine, run)? {
        if !lifecycle(engine, &child)?.terminal() {
            engine.cancel_tree(&child.id)?;
        }
    }
    Ok(())
}

/// The steering a completion was derived under: a known epoch, or what its
/// agent had received by a position (everything when unset).
#[derive(Clone, Copy)]
pub(super) enum Derived {
    Epoch(u64),
    Through(Option<u64>),
}

/// How a phase completion request came out.
pub(super) enum Acceptance {
    Accepted(Map<String, Value>),
    Rejected(String),
    Retry,
}

/// Accept a phase completion from the phase's root agent: the run is open,
/// the attempt current and its agent the one asking, the completion was
/// derived under the run's current steering epoch, and the extension, the
/// required fields and the routes accept it. It lands with the agent's end
/// and its result in one append conditioned on the ledger.
pub(super) fn accept(
    engine: &Engine,
    agent: &Conversation,
    binding: &Binding,
    completion: &Value,
    derived: Derived,
) -> Result<Acceptance, Error> {
    let ledger = Ledger::load(engine, &binding.run)?;
    let rejected = |reason: &str| Ok(Acceptance::Rejected(reason.to_owned()));
    if ledger.closed() {
        return rejected("the workflow is no longer accepting completions");
    }
    let current = "completion does not belong to the current phase attempt";
    let Some(entered) = ledger.entered.iter().find(|entered| {
        entered.phase == binding.phase
            && entered.attempt == binding.attempt
            && entered.agent.as_deref() == Some(agent.id.as_str())
    }) else {
        return rejected(current);
    };
    let mut fields = Map::new();
    fields.insert("subAgentId".into(), agent.id.clone().into());
    fields.insert("status".into(), Lifecycle::Completed.as_str().into());
    fields.insert("phase".into(), binding.phase.clone().into());
    fields.insert("attempt".into(), binding.attempt.into());
    if let Some(done) = ledger.completed_attempt(&binding.phase, binding.attempt) {
        if done.completion != *completion {
            return rejected("completion conflicts with the accepted attempt");
        }
        fields.insert("route".into(), json!(done.route));
        fields.insert("result".into(), done.output.clone());
        return Ok(Acceptance::Accepted(fields));
    }
    let (definition, topology) = match definition(engine, &ledger)? {
        Ok(found) => found,
        Err(reason) => return Ok(Acceptance::Rejected(reason)),
    };
    let graph = match ledger.graph(&topology) {
        Ok(graph) => graph,
        Err(reason) => return Ok(Acceptance::Rejected(reason)),
    };
    let Some(position) = graph
        .positions
        .get(&binding.phase)
        .filter(|position| position.attempt_id == entered.attempt_id)
    else {
        return rejected(current);
    };
    let seen = match derived {
        Derived::Epoch(epoch) => epoch,
        Derived::Through(through) => epoch_seen(engine, &agent.id, binding, ledger.epoch, through)?,
    };
    if seen != ledger.epoch {
        return Ok(Acceptance::Rejected(format!(
            "completion is stamped with intent epoch {seen} but the execution is at epoch {}; re-derive the contract",
            ledger.epoch
        )));
    }
    let Some(phase) = definition.phase(&binding.phase) else {
        return rejected(current);
    };
    let checked = phase_input(
        &ledger,
        &definition,
        &binding.phase,
        binding.attempt,
        position,
    )
    .and_then(|mut input| {
        input.agent = Some(agent.id.clone());
        let checked = check(&definition, phase, &input, completion)?;
        let report = definition.extension.report(&input, &checked)?;
        Ok((input, checked, report))
    });
    let (input, checked, report) = match checked {
        Ok(checked) => checked,
        Err(reason) => return Ok(Acceptance::Rejected(reason)),
    };
    let mut own = vec![completed(
        &input,
        &position.attempt_id,
        &checked,
        completion,
        report,
        Some(&agent.id),
    )];
    let mut elsewhere = None;
    if let Some(back) = return_append(engine, agent, Lifecycle::Completed, &checked.output)? {
        if back.conversation == ledger.id {
            own.extend(back.entries);
        } else {
            elsewhere = Some(back);
        }
    }
    let end = [end_status(agent, Lifecycle::Completed, &checked.output)];
    let mut writes = vec![
        Write {
            conversation: &ledger.id,
            after: Some(ledger.newest),
            entries: &own,
        },
        Write {
            conversation: &agent.id,
            after: None,
            entries: &end,
        },
    ];
    if let Some(back) = &elsewhere {
        writes.push(Write {
            conversation: &back.conversation,
            after: None,
            entries: &back.entries,
        });
    }
    match engine.log().append(engine.workspace(), &writes) {
        Ok(_) => {
            fields.insert(
                "route".into(),
                checked.route.clone().unwrap_or_default().into(),
            );
            fields.insert("result".into(), checked.output);
            Ok(Acceptance::Accepted(fields))
        }
        Err(LogError::Stale) => Ok(Acceptance::Retry),
        Err(LogError::Reused) => rejected("the agent has already ended"),
        Err(error) => Err(error.into()),
    }
}
