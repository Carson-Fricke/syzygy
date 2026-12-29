//! Enter a phase and admit its agents and subscriptions together.
use super::*;

/// Enter a phase attempt: spawn an agent phase's root agent, or record and
/// run a deterministic phase. An error is the reason the run fails.
pub(super) fn enter(
    engine: &Engine,
    run: &Conversation,
    ledger: &Ledger,
    definition: &Definition,
    name: &str,
    position: &Position,
    hold: &mut Hold,
) -> Result<Result<(), String>, Error> {
    let Some(phase) = definition.phase(name) else {
        return Ok(Err(format!("phase {name:?} is not declared")));
    };
    let attempt = ledger.next_attempt(name);
    let input = match phase_input(ledger, definition, name, attempt, position) {
        Ok(input) => input,
        Err(reason) => return Ok(Err(reason)),
    };
    let mut entered = Map::new();
    entered.insert("attempt_id".into(), position.attempt_id.clone().into());
    entered.insert(
        "inputs".into(),
        serde_json::to_value(&position.inputs).unwrap_or(Value::Null),
    );
    entered.insert(
        "source".into(),
        position.source.clone().map_or(Value::Null, Value::from),
    );
    match &phase.kind {
        PhaseKind::Agent(agent) => {
            let entering = Entering {
                engine,
                run,
                ledger,
                definition,
                name,
                attempt,
                attempt_id: &position.attempt_id,
            };
            enter_agent(&entering, agent, input, entered, hold)
        }
        PhaseKind::Deterministic { .. } => {
            entered.insert("kind".into(), "deterministic".into());
            let own = [
                phase_entry(name, attempt, "entered", entered),
                phase_entry(name, attempt, "invoked", Map::new()),
            ];
            let write = Write {
                conversation: &run.id,
                after: Some(ledger.newest),
                entries: &own,
            };
            ensure_held(hold)?;
            if claim(engine, write, hold)? {
                execute(engine, &run.id, definition, phase, &input, hold)?;
            }
            Ok(Ok(()))
        }
        PhaseKind::Terminal(_) => Ok(Err(format!("terminal phase {name:?} is not entered"))),
    }
}

/// The attempt of an agent phase that the driver is entering.
struct Entering<'a> {
    engine: &'a Engine,
    run: &'a Conversation,
    ledger: &'a Ledger,
    definition: &'a Definition,
    name: &'a str,
    attempt: u64,
    attempt_id: &'a str,
}

impl Entering<'_> {
    /// What binds an agent to the attempt: its root agent as the executor,
    /// or a participant.
    fn binding(&self, executor: bool) -> Binding {
        Binding {
            run: self.run.id.clone(),
            phase: self.name.to_owned(),
            attempt: self.attempt,
            executor,
            epoch: self.ledger.epoch,
            attempt_id: self.attempt_id.to_owned(),
        }
    }

    /// The entry with which the run awaits one of the attempt's agents.
    fn awaiting(&self, handle: String) -> NewEntry {
        entries::pending(&Awaiting {
            detail: json!({"phase": self.name, "attempt": self.attempt}),
            ..Awaiting::new(handle, Kind::Agent.as_str())
        })
    }
}

/// Enter an agent phase: spawn its root agent, or bind the one it reuses
/// again, with the participants that work beside it.
fn enter_agent(
    entering: &Entering<'_>,
    agent: &AgentPhase,
    mut input: PhaseInput,
    mut entered: Map<String, Value>,
    hold: &mut Hold,
) -> Result<Result<(), String>, Error> {
    let &Entering {
        engine,
        run,
        ledger,
        definition,
        name,
        attempt,
        ..
    } = entering;
    agent.agent.validate()?;
    let reused = reusable(engine, ledger, name, agent)?;
    let root = reused.as_ref().map_or_else(
        || format!("{}:{name}:{attempt}", run.id),
        |agent| agent.id.clone(),
    );
    input.agent = Some(root.clone());
    let mut spec = Agent::bind(agent.agent.clone());
    spec.returns_to = Some(run.id.clone());
    spec.workflow = Some(entering.binding(true));
    let seed = match definition.extension.seed(&input) {
        Ok(seed) => seed.unwrap_or_else(|| Seed::new(agent.assignment.clone())),
        Err(reason) => {
            ensure_held(hold)?;
            if reused.is_none() {
                refused(engine, run, &root, spec, &agent.assignment, &reason, hold)?;
            }
            return Ok(Err(reason));
        }
    };
    if blank(&seed.text) {
        return Ok(Err(format!("phase {name:?} has no assignment")));
    }
    let term = reused.as_ref().map_or(1, |agent| agent.term + 1);
    let (context, assignment) = opening(seed, term)?;
    let mut rebound = None;
    let mut root_spawn = None;
    match &reused {
        Some(agent) => {
            let mut first: Vec<&Delivery> = context.iter().collect();
            first.push(&assignment);
            rebound = Some(rebind(engine, agent, &spec, &first)?);
        }
        None => {
            root_spawn = Some(Spawn {
                id: Some(root.clone()),
                spec,
                assignment,
            });
        }
    }
    let participants = match participants(entering, agent, &input, &root)? {
        Ok(participants) => participants,
        Err(reason) => return Ok(Err(reason)),
    };
    let children = match prepare_agents(entering, root_spawn, &context, participants)? {
        Ok(children) => children,
        Err(reason) => return Ok(Err(reason)),
    };
    let helpers = if reused.is_some() {
        &children[..]
    } else {
        &children[1..]
    };
    let member = |id: String, role: String, owner: Option<String>, term: u64| {
        crate::workflows::AgentRefView {
            id,
            role,
            owner,
            term,
            phase: name.to_owned(),
            attempt_id: input.attempt_id.clone(),
        }
    };
    let members: Vec<_> = std::iter::once(member(
        root.clone(),
        agent.agent.spec().name.clone(),
        None,
        term,
    ))
    .chain(
        helpers
            .iter()
            .map(|c| member(c.id.clone(), c.role.clone(), Some(root.clone()), 1)),
    )
    .collect();
    let subscriptions = crate::workflows::feeds::bind(engine, ledger, &members, &definition.feeds)?;
    entered.insert("members".into(), json!(members));
    entered.insert("subscriptions".into(), json!(subscriptions));
    let participants: Vec<&str> = helpers.iter().map(|child| child.id.as_str()).collect();
    let handle = agent_handle(&root, term);
    entered.insert("kind".into(), "agent".into());
    entered.insert("handle".into(), handle.clone().into());
    entered.insert("agent".into(), root.into());
    entered.insert("participants".into(), participants.into());
    let mut own = vec![phase_entry(name, attempt, "entered", entered)];
    if reused.is_some() {
        own.push(entering.awaiting(handle));
    }
    own.extend(
        children
            .iter()
            .map(|child| entering.awaiting(child.id.clone())),
    );
    land_agents(entering, &own, rebound, children, hold)?;
    Ok(Ok(()))
}

/// The messages a root agent starts its `term` from: the seed's context, and
/// its assignment.
fn opening(seed: Seed, term: u64) -> Result<(Vec<Delivery>, Delivery), Error> {
    let assignment = match seed.assignment {
        Some(assignment) => assignment,
        None => {
            let id = if term > 1 {
                format!("assignment:{term}")
            } else {
                "assignment".to_owned()
            };
            let message = incoming(&id, &seed.text, sources::PARENT)?;
            Delivery::new(message, sources::PARENT).data(seed.data)
        }
    };
    Ok((seed.context, assignment))
}

/// The participants the extension puts beside the attempt's root agent,
/// bound to the attempt, once they all fit the run's limits.
fn participants(
    entering: &Entering<'_>,
    agent: &AgentPhase,
    input: &PhaseInput,
    root: &str,
) -> Result<Result<Vec<Spawn>, String>, Error> {
    let &Entering {
        engine, run, name, ..
    } = entering;
    let mut participants = match entering.definition.extension.participants(input) {
        Ok(participants) => participants,
        Err(reason) => return Ok(Err(reason)),
    };
    let Some(total) = participants
        .iter()
        .try_fold(agent.agent.delegation_budget(), |sum, child| {
            sum.checked_add(child.spec.config.delegation_budget())
        })
    else {
        return Ok(Err("phase children exceed the delegated budget".into()));
    };
    if let Some(denial) = agents::check_batch_limits(engine, run, 1 + participants.len(), total)? {
        return Ok(Err(denial.message));
    }
    for participant in &mut participants {
        if participant.id.is_none() {
            return Ok(Err(format!("a participant of phase {name:?} needs an id")));
        }
        participant.spec.workflow = Some(entering.binding(false));
        participant
            .spec
            .owner
            .get_or_insert_with(|| root.to_owned());
        participant.spec.returns_to = Some(run.id.clone());
    }
    Ok(Ok(participants))
}

/// The agents the attempt creates, ready to land: its root agent, unless it
/// is reused, then the participants.
fn prepare_agents(
    entering: &Entering<'_>,
    root: Option<Spawn>,
    context: &[Delivery],
    participants: Vec<Spawn>,
) -> Result<Result<Vec<Child>, String>, Error> {
    // The root agent reads its context before its assignment.
    let root = root.map(|spawn| (context, spawn));
    let participants = participants.into_iter().map(|spawn| (&[][..], spawn));
    let mut children = Vec::new();
    for (context, spawn) in root.into_iter().chain(participants) {
        let id = spawn.id.unwrap_or_default();
        let mut first: Vec<&Delivery> = context.iter().collect();
        first.push(&spawn.assignment);
        let prepared = prepare_spawn(entering.engine, entering.run, id, spawn.spec, &first, false)?;
        match prepared {
            Ok(child) => children.push(child),
            Err(denial) => return Ok(Err(denial.message)),
        }
    }
    Ok(Ok(children))
}

/// Land an agent phase's entry: the run's `own` entries, the reused root
/// agent's new term and the created agents, in one append.
fn land_agents(
    entering: &Entering<'_>,
    own: &[NewEntry],
    mut rebound: Option<Append>,
    mut children: Vec<Child>,
    hold: &mut Hold,
) -> Result<(), Error> {
    let run = &entering.run.id;
    // These copies and the phase entry that consumes them land
    // together. The run position protects a concurrent steering.
    for (epoch, steering) in &entering.ledger.deferred {
        let copy = steering_entry(run, *epoch, steering)?;
        if let Some(rebound) = &mut rebound {
            rebound.entries.push(copy.clone());
        }
        for child in &mut children {
            child.creation.entries.push(copy.clone());
        }
    }
    let mut writes = vec![Write {
        conversation: run,
        after: Some(entering.ledger.newest),
        entries: own,
    }];
    if let Some(rebound) = &rebound {
        writes.push(Write {
            conversation: &rebound.conversation,
            after: None,
            entries: &rebound.entries,
        });
    }
    writes.extend(children.iter().map(|child| Write {
        conversation: &child.id,
        after: None,
        entries: &child.creation.entries,
    }));
    ensure_held(hold)?;
    landed(entering.engine, &writes, Some(hold))?;
    Ok(())
}

/// Record a phase attempt's root agent whose assignment the extension
/// refused to seed: it starts from the phase's own prompt and has failed
/// with the reason, so the attempt shows who could not start it.
fn refused(
    engine: &Engine,
    run: &Conversation,
    root: &str,
    spec: Agent,
    prompt: &str,
    reason: &str,
    hold: &mut Hold,
) -> Result<(), Error> {
    if blank(prompt) {
        return Ok(());
    }
    let assignment = Delivery::assignment(prompt)?;
    let child = match prepare_spawn(engine, run, root.to_owned(), spec, &[&assignment], false)? {
        Ok(child) => child,
        Err(_) => return Ok(()),
    };
    let mut entries = child.creation.entries;
    entries.push(agents::end_entry(
        1,
        Lifecycle::Failed,
        &json!({"failure": reason}),
    ));
    let write = Write {
        conversation: &child.id,
        after: None,
        entries: &entries,
    };
    match engine.log().append_held(engine.workspace(), &[write], hold) {
        Ok(_) | Err(LogError::Reused) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// The earlier root agent a revisit of an agent phase binds again: that of
/// the phase's newest attempt, when the phase reuses its agent and that
/// agent completed.
fn reusable(
    engine: &Engine,
    ledger: &Ledger,
    phase: &str,
    agent: &AgentPhase,
) -> Result<Option<Conversation>, Error> {
    if agent.reuse == crate::configuration::ReusePolicy::Fresh {
        return Ok(None);
    }
    let Some(previous) = ledger
        .entered
        .iter()
        .rev()
        .filter(|entered| entered.phase == phase)
        .find_map(|entered| entered.agent.clone())
    else {
        return Ok(None);
    };
    let conversation = match engine.conversation(&previous) {
        Ok(conversation) => conversation,
        Err(Error::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let completed = lifecycle(engine, &conversation)? == Lifecycle::Completed;
    Ok(completed.then_some(conversation))
}

/// The entries that bind a completed agent again for a new term with
/// `spec`, starting from the `first` messages.
fn rebind(
    engine: &Engine,
    agent: &Conversation,
    spec: &Agent,
    first: &[&Delivery],
) -> Result<Append, Error> {
    let body = serde_json::to_value(spec)
        .map_err(|error| Error::Invalid(format!("unserializable spec: {error}")))?;
    let mut messages = Vec::new();
    for delivery in first {
        messages.extend(Append::delivery(&agent.id, delivery)?.entries);
    }
    agents::rebind(engine, agent, body, messages)
}
