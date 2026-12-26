//! Creating a child conversation: the limits it must fit, the tools and
//! budget it gets, and the entries that create it.

use std::collections::BTreeSet;

use serde_json::Value;
use sha2::{Digest, Sha256};
use syzygy_runtime_storage::NewEntry;
use uuid::Uuid;

use super::{Lifecycle, ancestors, children, lifecycle};
use crate::{
    Agent, Append, Conversation, Delivery, Denial, Engine, Error, Kind, entries::kinds::SPEC,
};

/// What a conversation may delegate: an agent's or a run's budget. A chat's
/// is unbounded.
pub(super) fn budget(conversation: &Conversation) -> Option<u64> {
    if conversation.kind == Kind::Agent {
        return Agent::assignment(conversation).map(|b| b.config.delegation_budget());
    }
    let budget = conversation
        .spec
        .as_ref()
        .and_then(|spec| spec.get("budget"))
        .and_then(Value::as_u64);
    (conversation.kind != Kind::Chat).then(|| budget.unwrap_or(0))
}

/// What an agent takes from its caller's delegation budget: the budget it was
/// granted, and one more for a task handed to a delegate.
fn cost(agent: &Agent) -> u64 {
    let granted = agent.config.delegation_budget();
    granted.saturating_add(agent.task.into())
}

/// What the children of `id` have taken from its delegation budget. A
/// spawned child or a run gives back what it was granted when it ends. A task
/// handed to a delegate doesn't: the budget says how many it may hand out.
pub(super) fn spent(engine: &Engine, id: &str) -> Result<u64, Error> {
    let mut total = 0_u64;
    for child in children(engine, id)? {
        // A rebind replaces the current spec, but all earlier task assignments
        // are durable budget debits. Live steering writes no new spec.
        if child.term > 1 && child.kind == Kind::Agent {
            let specs = engine.log().read(
                &syzygy_runtime_storage::Query::conversation(engine.workspace(), &child.id)
                    .kinds(&[SPEC]),
            )?;
            for prior in specs.into_iter().rev().skip(1) {
                let agent: Agent = serde_json::from_value(prior.body)
                    .map_err(|e| Error::Invalid(e.to_string()))?;
                if agent.task {
                    total = total.saturating_add(cost(&agent));
                }
            }
        }
        let agent = Agent::assignment(&child);
        let taken = agent
            .as_ref()
            .map_or_else(|| budget(&child).unwrap_or(0), cost);
        let kept = agent.is_some_and(|agent| agent.task);
        if taken > 0 && (kept || !lifecycle(engine, &child)?.terminal()) {
            total = total.saturating_add(taken);
        }
    }
    Ok(total)
}

/// Whether `caller` may take on one more child with `wanted` budget: it sits
/// no deeper than the limit, has fewer pending or running children than the
/// limit, and has that much budget left after what its children took.
pub(crate) fn check_limits(
    engine: &Engine,
    caller: &Conversation,
    wanted: u64,
) -> Result<Option<Denial>, Error> {
    check_batch_limits(engine, caller, 1, wanted)
}

/// All siblings created by a single append share one reservation.
pub(crate) fn check_batch_limits(
    engine: &Engine,
    caller: &Conversation,
    count: usize,
    wanted: u64,
) -> Result<Option<Denial>, Error> {
    limits(engine, caller, budget(caller), count, wanted)
}

/// The limits, for a caller with `budget` to delegate, or any amount.
fn limits(
    engine: &Engine,
    caller: &Conversation,
    budget: Option<u64>,
    count: usize,
    wanted: u64,
) -> Result<Option<Denial>, Error> {
    let settings = engine.settings();
    if ancestors(engine, caller)?.len() > settings.max_depth {
        let message = format!(
            "sub-agent depth exceeds the maximum of {}",
            settings.max_depth
        );
        return Ok(Some(Denial::new("depth", message)));
    }
    let mut active = 0;
    for child in children(engine, &caller.id)? {
        let status = lifecycle(engine, &child)?;
        active += usize::from(matches!(status, Lifecycle::Pending | Lifecycle::Running));
    }
    if count > settings.max_children.saturating_sub(active) {
        let message = format!(
            "maximum of {} active children reached",
            settings.max_children
        );
        return Ok(Some(Denial::new("children", message)));
    }
    if let Some(budget) = budget {
        let left = budget.saturating_sub(spent(engine, &caller.id)?);
        if wanted > left {
            let message =
                format!("child delegated budget {wanted} exceeds the {left} its parent has left");
            return Ok(Some(Denial::new("budget", message)));
        }
    }
    Ok(None)
}

/// The tools `caller` may hand on: an agent's own allowance, or what the
/// host offers it. None for a workflow run, whose definition names its
/// phases' tools.
fn allowance(engine: &Engine, caller: &Conversation) -> Result<Option<BTreeSet<String>>, Error> {
    if let Some(tools) = Agent::assignment(caller).and_then(|spec| spec.config.tool_allowance()) {
        return Ok(Some(tools.into_iter().collect()));
    }
    if caller.kind == Kind::Workflow {
        return Ok(None);
    }
    let current = match engine.configuration_at(&caller.id, u64::MAX) {
        Ok(c) => Some(c),
        Err(Error::NotFound(_)) => None,
        Err(e) => return Err(e),
    };
    let resources = engine
        .host()
        .resources(caller, current.as_ref())
        .map_err(Error::host)?;
    let names = resources.registry.tools.keys().cloned().collect();
    Ok(Some(names))
}

/// Narrow the requested tools to the allowance and return those dropped. A
/// spec that names none gets the whole allowance.
fn restrict(spec: &mut Agent, allowance: Option<BTreeSet<String>>) -> Result<Vec<String>, Error> {
    let Some(allowed) = allowance else {
        return Ok(vec![]);
    };
    let requested = spec.config.tool_allowance();
    let Some(requested) = requested else {
        spec.config = spec
            .config
            .with_tools(crate::configuration::ToolSelection::new(allowed))?;
        return Ok(vec![]);
    };
    let (kept, dropped): (Vec<_>, Vec<_>) = requested
        .into_iter()
        .partition(|name| allowed.contains(name));
    if !dropped.is_empty() {
        spec.config = spec
            .config
            .with_tools(crate::configuration::ToolSelection::new(kept))?;
    }
    Ok(dropped)
}

/// The entries that create a child conversation. It inherits its parent's
/// metadata, so workers that filter on it run the whole tree.
pub(crate) fn creation(
    id: &str,
    parent: &Conversation,
    kind: Kind,
    second: NewEntry,
    rest: Vec<NewEntry>,
) -> Append {
    let mut metadata = crate::branching::owned_metadata(&parent.metadata);
    metadata.insert("kind".into(), kind.as_str().into());
    let mut entries = vec![NewEntry::conversation(Some(&parent.id), metadata), second];
    entries.extend(rest);
    Append {
        conversation: id.to_owned(),
        entries,
    }
}

/// A child id made from the call that creates it, so writing the call's
/// entries again names the same child.
pub(crate) fn derived(prefix: &str, caller: &str, call: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(format!("{caller}\n{call}")));
    format!("{prefix}-{}", &digest[..24])
}

pub(crate) fn fresh(prefix: &str) -> String {
    format!("{prefix}-{}", Uuid::new_v4().simple())
}

pub(crate) fn valid_id(id: &str) -> Result<(), Error> {
    if id.trim().is_empty() || id.trim() != id {
        return Err(Error::Invalid(
            "a conversation id is nonblank text without surrounding space".into(),
        ));
    }
    Ok(())
}

/// A child ready to land: the entries that create it, the role and return
/// target its spec settled on, and the tools it was refused.
pub(crate) struct Child {
    pub id: String,
    pub role: String,
    pub returns_to: String,
    pub creation: Append,
    pub dropped: Vec<String>,
}

/// Check a spawn and build its child, whose first messages are `first`, in
/// order. The host's policy runs first when `authorize` is set, then the
/// engine narrows the tools and checks the limits.
pub(crate) fn prepare_spawn(
    engine: &Engine,
    caller: &Conversation,
    id: String,
    mut spec: Agent,
    first: &[&Delivery],
    authorize: bool,
) -> Result<Result<Child, Denial>, Error> {
    if let Some(denial) = refuse_ended(engine, caller)? {
        return Ok(Err(denial));
    }
    if authorize && let Err(denial) = engine.host().authorize_spawn(caller, &mut spec) {
        return Ok(Err(denial));
    }
    if spec.config.spec().name.trim().is_empty() {
        return Ok(Err(Denial::new("role", "role must be non-empty text")));
    }
    spec.config.validate()?;
    let dropped = restrict(&mut spec, allowance(engine, caller)?)?;
    if let Some(denial) = check_limits(engine, caller, cost(&spec))? {
        return Ok(Err(denial));
    }
    build(caller, id, spec, vec![], first, dropped).map(Ok)
}

/// Check a task before setting up its workspace. The request that offered the delegate
/// fixed its definition, so the host may refuse the task but not change that.
pub(crate) fn prepare_delegate(
    engine: &Engine,
    caller: &Conversation,
    id: String,
    mut spec: Agent,
    settings: impl FnOnce() -> Result<Vec<NewEntry>, Error>,
    assignment: &Delivery,
    budget: u64,
) -> Result<Result<Child, Denial>, Error> {
    if let Some(denial) = refuse_ended(engine, caller)? {
        return Ok(Err(denial));
    }
    spec.task = true;
    spec.returns_to = Some(caller.id.clone());
    let (config, returns_to) = (spec.config.clone(), spec.returns_to.clone());
    if let Err(denial) = engine.host().authorize_spawn(caller, &mut spec) {
        return Ok(Err(denial));
    }
    if spec.config != config || spec.returns_to != returns_to || !spec.task {
        let message = "host changed the authorized delegation";
        return Ok(Err(Denial::new("changed", message)));
    }
    if let Some(mut denial) = limits(engine, caller, Some(budget), 1, cost(&spec))? {
        if denial.code == "budget" {
            denial.message = "delegation budget exhausted".into();
        }
        return Ok(Err(denial));
    }
    build(caller, id, spec, settings()?, &[assignment], vec![]).map(Ok)
}

fn refuse_ended(engine: &Engine, caller: &Conversation) -> Result<Option<Denial>, Error> {
    let ended = lifecycle(engine, caller)?.terminal();
    Ok(ended.then(|| {
        let message = format!("{} has ended and cannot spawn", caller.id);
        Denial::new("ended", message)
    }))
}

/// The child's entries: its spec, its `settings` and its `first` messages.
fn build(
    caller: &Conversation,
    id: String,
    mut spec: Agent,
    settings: Vec<NewEntry>,
    first: &[&Delivery],
    dropped: Vec<String>,
) -> Result<Child, Error> {
    let returns_to = spec
        .returns_to
        .get_or_insert_with(|| caller.id.clone())
        .clone();
    let body = serde_json::to_value(&spec)
        .map_err(|error| Error::Invalid(format!("unserializable spec: {error}")))?;
    let mut rest = settings;
    for delivery in first {
        rest.extend(Append::delivery(&id, delivery)?.entries);
    }
    let spec_entry = NewEntry::new(SPEC, SPEC, body);
    Ok(Child {
        role: spec.config.spec().name.clone(),
        returns_to,
        creation: creation(&id, caller, Kind::Agent, spec_entry, rest),
        dropped,
        id,
    })
}
