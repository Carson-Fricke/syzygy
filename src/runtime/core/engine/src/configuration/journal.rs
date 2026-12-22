//! Configuration events are append-only. Reads need only the log and never a live registry.
use super::*;
use crate::{Engine, Error, Window};
use serde_json::json;
use syzygy_runtime_storage::{Metadata, NewEntry, Write};

pub const DEFINITIONS: &str = "syzygy:specs";
pub const DEFINITION: &str = "agent.spec";
pub const CREATED: &str = "config.created";
pub const CHANGED: &str = "config.changed";
pub const RESOLVED: &str = "config.resolved";
pub const FACT: &str = "fact";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Creation {
    pub term: u64,
    pub by: String,
    pub spec: SpecHash,
    selections: Box<ParameterSelections>,
    pub effective: Resolution,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    /// The definition that replaces the conversation's, when it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<SpecHash>,
    selections: Box<ParameterSelections>,
    pub by: String,
    pub effective: Resolution,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Configuration {
    pub position: u64,
    pub config: AgentConfig,
    pub effective: Resolution,
    pub last_request: Option<Resolution>,
    /// The configuration `last_request` ran under.
    requested: Option<AgentConfig>,
    pub facts: Facts,
    pub events: Vec<(u64, ContextEvent)>,
}

impl From<ConfigError> for Error {
    fn from(err: ConfigError) -> Self {
        Self::Invalid(err.to_string())
    }
}
fn record<T: serde::de::DeserializeOwned>(body: Value) -> Result<T, Error> {
    serde_json::from_value(body).map_err(|err| Error::Invalid(err.to_string()))
}
fn change(facts: &Facts, old: Option<&Facts>) -> FactChange {
    FactChange {
        facts: facts.clone(),
        changed: facts.changes(old),
    }
}

pub struct Authority<'a> {
    pub actor: &'a str,
    pub registries: &'a Registries,
    pub policy: &'a dyn HostPolicy,
}
impl Authority<'_> {
    fn validate(
        &self,
        config: &AgentConfig,
        events: &[(u64, ContextEvent)],
    ) -> Result<Resolution, Error> {
        if self.actor.trim().is_empty() {
            return Err(Error::Invalid("Host: an actor is required".into()));
        }
        let prepared = config.compile(self.registries, self.policy, events, vec![], false)?;
        self.policy
            .check_actor(self.actor)
            .map_err(|s| Layer::Host.rejects(s))?;
        Ok(prepared.snapshot)
    }
}
impl Engine {
    pub fn create_configured(
        &self,
        id: &str,
        config: &AgentConfig,
        mut facts: Facts,
        authority: &Authority<'_>,
    ) -> Result<(), Error> {
        if id.trim().is_empty()
            || id.trim() != id
            || id == DEFINITIONS
            || self.deleted(id)?.is_some()
        {
            return Err(Error::Invalid("invalid chat id".into()));
        }
        facts.permissions = *config
            .spec
            .permissions
            .value(config.selections.permissions.as_ref());
        let initial = change(&facts, None);
        let effective = authority.validate(config, &[(3, ContextEvent::Facts(initial.clone()))])?;
        let created = Creation {
            term: 1,
            by: authority.actor.into(),
            spec: config.spec_hash.clone(),
            selections: config.selections.clone(),
            effective,
        };
        let start = [
            NewEntry::conversation(
                None,
                Metadata::from([
                    ("kind".into(), "chat".into()),
                    ("actor".into(), authority.actor.into()),
                ]),
            ),
            NewEntry::new(CREATED, CREATED, json!(created)),
            NewEntry::new("fact:3", FACT, json!(initial)),
        ];
        self.append_config(id, 0, &start, config, authority)
    }
    fn append_config(
        &self,
        id: &str,
        position: u64,
        entries: &[NewEntry],
        config: &AgentConfig,
        authority: &Authority<'_>,
    ) -> Result<(), Error> {
        // Keep every referenced definition in the same atomic write as the parent.
        let mut definitions = vec![NewEntry::conversation(
            None,
            Metadata::from([("kind".into(), "definitions".into())]),
        )];
        let mut pending = vec![config];
        let mut seen = BTreeSet::new();
        while let Some(c) = pending.pop() {
            if !seen.insert(c.version()) {
                continue;
            }
            if c != config {
                authority.validate(c, &[])?;
            }
            let key = format!("spec:{}", c.spec_hash);
            if !definitions.iter().any(|d| d.id == key) {
                definitions.push(NewEntry::new(key, DEFINITION, json!(c.spec)));
            }
            for role in c.delegates() {
                pending.push(
                    authority
                        .registries
                        .delegates
                        .get(role)
                        .ok_or_else(|| Error::Invalid(format!("missing delegate {role}")))?,
                );
            }
        }
        let query = syzygy_runtime_storage::Query::conversation(self.workspace(), DEFINITIONS);
        let ids: Vec<_> = definitions.iter().map(|d| d.id.as_str()).collect();
        loop {
            let found = self.log().read(&query.ids(&ids))?;
            if found
                .iter()
                .any(|entry| !definitions.iter().any(|d| entry.matches(d)))
            {
                return Err(Error::Conflict("inconsistent spec ledger".into()));
            }
            let missing: Vec<_> = definitions
                .iter()
                .filter(|d| !found.iter().any(|f| f.matches(d)))
                .cloned()
                .collect();
            let mut writes = vec![Write {
                conversation: id,
                after: Some(position),
                entries,
            }];
            if !missing.is_empty() {
                writes.push(Write {
                    conversation: DEFINITIONS,
                    after: None,
                    entries: &missing,
                })
            }
            match self.log().append(self.workspace(), &writes) {
                Ok(_) => return Ok(()),
                Err(syzygy_runtime_storage::LogError::Reused)
                    if !missing.is_empty()
                        && self.log().read(&query.ids(&ids))?.len() > found.len() =>
                {
                    continue;
                }
                Err(err) => return Err(err.into()),
            }
        }
    }
    fn recorded_assignment(
        &self,
        spec: &SpecHash,
        selections: Box<ParameterSelections>,
    ) -> Result<AgentConfig, Error> {
        let hash = format!("spec:{spec}");
        let definition = self
            .log()
            .read(
                &syzygy_runtime_storage::Query::conversation(self.workspace(), DEFINITIONS)
                    .ids(&[&hash])
                    .kinds(&[DEFINITION]),
            )?
            .into_iter()
            .next()
            .ok_or_else(|| Error::NotFound(hash.clone()))?;
        let mut config = Arc::new(record::<AgentSpec>(definition.body)?).default_config();
        if &config.spec_hash != spec {
            return Err(Error::Invalid("spec content hash mismatch".into()));
        }
        config.selections = selections;
        config.validate()?;
        Ok(config)
    }

    pub fn configuration_at(&self, id: &str, through: u64) -> Result<Configuration, Error> {
        let entries = self.entries(
            id,
            Window {
                before: through.checked_add(1),
                ..Default::default()
            },
        )?;
        let position = entries.last().map_or(0, |e| e.position);
        let start = entries.iter().rposition(|e| e.kind == CREATED).unwrap_or(0);
        let mut entries = entries.into_iter().skip(start);
        let creation: Creation = record(
            entries
                .find(|e| e.kind == CREATED)
                .ok_or_else(|| Error::NotFound(format!("configuration for {id}")))?
                .body,
        )?;
        let mut config = self.recorded_assignment(&creation.spec, creation.selections)?;
        let mut effective = creation.effective;
        let mut last_request: Option<Resolution> = None;
        let mut requested: Option<AgentConfig> = None;
        let mut facts = None;
        let mut events = vec![];
        let mut outputs = BTreeMap::new();
        // A request lands with the changes it carries right behind it. They
        // belong where it starts, before its reply.
        let mut request = None;
        for entry in entries {
            match entry.kind.as_str() {
                crate::entries::kinds::MODEL => request = Some(entry.position),
                FACT | RESOLVED => {}
                _ => request = None,
            }
            let position = request.unwrap_or(entry.position);
            match entry.kind.as_str() {
                crate::entries::kinds::JOB => {
                    let job: crate::Job = record(entry.body)?;
                    if let Some(path) = job.detail.get("output").and_then(Value::as_str) {
                        outputs.insert(job.id, PathBuf::from(path));
                    }
                }
                crate::entries::kinds::JOB_FINISHED => {
                    let end: crate::JobEnd = record(entry.body)?;
                    events.push((
                        entry.position,
                        ContextEvent::Notice(Notice::JobEnded {
                            output: outputs.get(&end.id).cloned(),
                            job: end.id,
                            status: if end.ok {
                                JobStatus::Succeeded
                            } else {
                                JobStatus::Failed
                            },
                        }),
                    ));
                }
                CHANGED => {
                    let change: Change = record(entry.body)?;
                    if let Some(spec) = &change.spec {
                        config = self.recorded_assignment(spec, change.selections)?;
                    } else {
                        config.selections = change.selections;
                        config.validate()?;
                    }
                    effective = change.effective;
                }
                FACT => {
                    let change: FactChange = record(entry.body)?;
                    facts = Some(change.facts.clone());
                    let at = if events.is_empty() { 1 } else { position };
                    events.push((at, ContextEvent::Facts(change)));
                }
                RESOLVED => {
                    let resolution: Resolution = record(entry.body)?;
                    if let (Some(old), Some(was)) = (&last_request, &requested) {
                        old.follow(was, &resolution, &config, position, &mut events);
                    }
                    effective = resolution.clone();
                    last_request = Some(resolution);
                    requested = Some(config.clone());
                }
                // The context starts over from the checkpoint, so later
                // requests begin with the settings in force.
                crate::entries::kinds::CHECKPOINT => events.retain(|(_, event)| {
                    !matches!(
                        event,
                        ContextEvent::Reasoning { .. } | ContextEvent::Guidance { .. }
                    )
                }),
                _ => {}
            }
        }
        Ok(Configuration {
            position,
            config,
            effective,
            last_request,
            requested,
            events,
            facts: facts.ok_or_else(|| Error::Invalid("missing initial facts".into()))?,
        })
    }

    pub fn change_config(
        &self,
        id: &str,
        expected: u64,
        candidate: &AgentConfig,
        authority: &Authority<'_>,
    ) -> Result<(), Error> {
        let mut current = self.configuration_at(id, expected)?;
        if expected != current.position {
            return Err(Error::Conflict("stale configuration".into()));
        }
        let replaced = candidate.spec_hash != current.config.spec_hash;
        if replaced {
            let (old, new) = (&current.config.spec, &candidate.spec);
            if old.input != new.input
                || old.completion != new.completion
                || old.contract != new.contract
            {
                return Err(Error::Invalid(
                    "a running conversation keeps its input, completion and contract".into(),
                ));
            }
            authority
                .policy
                .replace(authority.actor, &current.config, candidate)
                .map_err(|s| Layer::Host.rejects(s))?;
        }
        let mut facts = current.facts.clone();
        facts.permissions = *candidate
            .spec
            .permissions
            .value(candidate.selections.permissions.as_ref());
        let delta = change(&facts, Some(&current.facts));
        if !delta.changed.is_empty() {
            current
                .events
                .push((expected + 2, ContextEvent::Facts(delta.clone())))
        }
        let effective = authority.validate(candidate, &current.events)?;
        authority
            .policy
            .change(authority.actor, &current.config, candidate)
            .map_err(|s| Layer::Host.rejects(s))?;
        let event = Change {
            spec: replaced.then(|| candidate.spec_hash.clone()),
            by: authority.actor.into(),
            selections: candidate.selections.clone(),
            effective,
        };
        let mut entries = vec![NewEntry::new(
            format!("{CHANGED}:{}", expected + 1),
            CHANGED,
            json!(event),
        )];
        if !delta.changed.is_empty() {
            entries.push(NewEntry::new(
                format!("fact:{}", expected + 2),
                FACT,
                json!(delta),
            ))
        }
        self.append_config(id, expected, &entries, candidate, authority)
    }
    /// Why the next request would process the conversation again if it
    /// changed to `candidate`. Nothing is saved.
    pub fn reprocessing(
        &self,
        id: &str,
        candidate: &AgentConfig,
        authority: &Authority<'_>,
    ) -> Result<Vec<Reprocess>, Error> {
        let current = self.configuration_at(id, u64::MAX)?;
        let next = authority.validate(candidate, &current.events)?;
        Ok(match (&current.last_request, &current.requested) {
            (Some(last), Some(was)) => last.reprocessing(was, &next, candidate),
            _ => vec![],
        })
    }
    pub fn record_facts(&self, id: &str, expected: u64, facts: Facts) -> Result<(), Error> {
        let current = self.configuration_at(id, expected)?;
        if current.facts.permissions != facts.permissions {
            return Err(Error::Invalid(
                "permissions are selected through configuration".into(),
            ));
        }
        let delta = change(&facts, Some(&current.facts));
        if !delta.changed.is_empty() {
            let entry = NewEntry::new(format!("fact:{}", expected + 1), FACT, json!(delta));
            self.log().append(
                self.workspace(),
                &[Write {
                    conversation: id,
                    after: Some(expected),
                    entries: &[entry],
                }],
            )?;
        }
        Ok(())
    }
}

impl Resources {
    /// The embedding host may withdraw a member of its parameterized tool
    /// catalog between requests. Never extend an explicit selection, or
    /// silently drop a tool required by a fixed setting.
    pub(crate) fn withdrawal(&self, current: &Configuration) -> Result<Option<NewEntry>, Error> {
        let old = &current.config;
        if !matches!(old.spec.application_tools, Setting::Parameter { .. }) {
            return Ok(None);
        }
        let retained = old
            .application_tools()
            .iter()
            .filter(|name| self.registry.tools.contains_key(*name))
            .cloned()
            .collect::<Vec<_>>();
        if retained.len() == old.application_tools().len() {
            return Ok(None);
        }
        let next = old.with_tools(ToolSelection::new(retained))?;
        let authority = Authority {
            actor: &self.actor,
            registries: &self.registry,
            policy: self.policy.as_ref(),
        };
        let effective = authority.validate(&next, &current.events)?;
        self.policy
            .change(&self.actor, old, &next)
            .map_err(|s| Layer::Host.rejects(s))?;
        let change = Change {
            spec: None,
            by: self.actor.clone(),
            selections: next.selections,
            effective,
        };
        Ok(Some(NewEntry::new(
            format!("{CHANGED}:{}", current.position + 1),
            CHANGED,
            json!(change),
        )))
    }
}

/// Registry objects bound to the actor and the workspace of the request.
/// Each transport is keyed by the provider, account fingerprint and wire model.
pub struct Resources {
    pub actor: String,
    pub registry: Arc<Registries>,
    pub policy: Arc<dyn HostPolicy>,
    pub providers: BTreeMap<ProviderBinding, crate::Model>,
    pub config: AgentConfig,
    pub facts: Facts,
}
impl Resources {
    pub(crate) fn compose(
        &self,
        previous: Option<&Configuration>,
        through: u64,
    ) -> Result<(Compilation, Option<FactChange>), ConfigError> {
        let mut events = previous.map(|c| c.events.clone()).unwrap_or_default();
        let delta = change(&self.facts, previous.map(|c| &c.facts));
        let delta = (!delta.changed.is_empty()).then_some(delta);
        if let Some(change) = &delta {
            let at = if previous.is_none() { 1 } else { through + 1 };
            events.push((at, ContextEvent::Facts(change.clone())));
        }
        let compile = |events: &[_]| {
            self.config
                .compile(&self.registry, self.policy.as_ref(), events, vec![], false)
        };
        let mut prepared = compile(&events)?;
        self.policy
            .check_actor(&self.actor)
            .map_err(|s| Layer::Host.rejects(s))?;
        if let Some((last, was)) =
            previous.and_then(|c| Some((c.last_request.as_ref()?, c.requested.as_ref()?)))
        {
            let position = through + 1 + u64::from(delta.is_some());
            let mut next = events.clone();
            last.follow(was, &prepared.snapshot, &self.config, position, &mut next);
            if next != events {
                prepared = compile(&next)?;
            }
        }
        Ok((prepared, delta))
    }
}
impl Configuration {
    pub fn prepare(&self, resources: &Resources) -> Result<Compilation, ConfigError> {
        if resources.config != self.config {
            return Err(Layer::Host.rejects("configuration changed"));
        }
        resources.compose(Some(self), self.position).map(|(p, _)| p)
    }
    pub fn metadata(&self) -> &Value {
        &self.config.spec.metadata
    }
}
impl Engine {
    /// A changed resolution follows the request in the same atomic claim.
    /// Later configuration changes must never affect uncompleted calls.
    fn request_configuration(&self, id: &str, through: u64) -> Result<Configuration, Error> {
        let key = format!("{RESOLVED}:{}", through + 1);
        let position = self
            .log()
            .read(
                &syzygy_runtime_storage::Query::conversation(self.workspace(), id)
                    .ids(&[&key])
                    .kinds(&[RESOLVED]),
            )?
            .first()
            .map_or(through, |e| e.position);
        self.configuration_at(id, position)
    }
    pub(crate) fn recover_tools(
        &self,
        conversation: &crate::Conversation,
        through: u64,
    ) -> Result<Arc<crate::ToolSet>, crate::HostError> {
        let recorded = self.request_configuration(&conversation.id, through)?;
        let resources = self.host().resources(conversation, Some(&recorded))?;
        resources.policy.check_actor(&resources.actor)?;
        let snapshot = recorded
            .last_request
            .as_ref()
            .ok_or("missing originating request configuration")?;
        let mut registry = (*resources.registry).clone();
        let binding = &snapshot.resolved.binding;
        registry
            .models
            .insert(snapshot.catalog.model.clone(), snapshot.catalog.clone());
        registry
            .accounts
            .retain(|a| a.provider == binding.provider && a.fingerprint == binding.account);
        if let Some(provider) = registry.providers.get_mut(&binding.provider) {
            provider.models = ModelSource::Listed(vec![snapshot.provider_model.clone()]);
        }
        let prepared = recorded.config.compile(
            &registry,
            resources.policy.as_ref(),
            &recorded.events,
            vec![],
            false,
        )?;
        if &prepared.snapshot != snapshot {
            return Err("cannot recover original tool bindings".into());
        }
        Ok(prepared.handlers)
    }
}
impl crate::ToolContext {
    /// The request's configuration at admission, independent of later changes.
    pub fn configuration(&self) -> Result<Configuration, Error> {
        let model = self
            .engine
            .log()
            .read(
                &syzygy_runtime_storage::Query::conversation(&self.workspace, &self.conversation)
                    .ids(&[&crate::ids::model(&self.invocation)]),
            )?
            .into_iter()
            .next()
            .ok_or_else(|| Error::NotFound(self.invocation.clone()))?;
        let request: crate::read::RequestStart = record(model.body)?;
        self.engine
            .request_configuration(&self.conversation, request.through)
    }
}

/// Delegate only to a definition selected by the author and authorized by the host.
pub struct DelegateTool;
impl DelegateTool {
    pub fn parameters() -> Value {
        json!({"type":"object","properties":{"role":{"type":"string"},"task":{"type":"string","minLength":1}},"required":["role","task"],"additionalProperties":false})
    }
}
impl Tool for DelegateTool {
    fn call(
        &self,
        ctx: &crate::ToolContext,
        args: &serde_json::Map<String, Value>,
    ) -> Result<crate::ToolOutcome, crate::ToolError> {
        use crate::{Append, Delivery, Kind, Pending, ToolFailure, ToolOutcome, agents, sources};
        let fail = |why: &str| ToolOutcome::failed(ToolFailure::new("denied", why));
        let role = args
            .get("role")
            .and_then(Value::as_str)
            .ok_or("missing delegate")?;
        let task = args
            .get("task")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or("empty task")?;
        let saved = ctx.configuration().map_err(agents::tool_error)?;
        let original = saved.last_request.as_ref().ok_or("unrecorded delegation")?;
        let Some(version) = original.delegate_versions.get(role) else {
            return Ok(fail("unauthorized delegate"));
        };
        let engine = &ctx.engine;
        let caller = engine
            .conversation(&ctx.conversation)
            .map_err(agents::tool_error)?;
        let resources = engine
            .host()
            .resources(&caller, Some(&saved))
            .map_err(|e| format!("delegate resources: {e:?}"))?;
        resources.policy.check_actor(&resources.actor)?;
        let delegate = resources
            .registry
            .delegates
            .get(role)
            .filter(|c| c.version() == *version)
            .ok_or_else(|| format!("missing delegate version for {role}"))?;
        let spent = engine
            .agent(&caller.id)
            .map_err(agents::tool_error)?
            .budget_spent;
        if spent.saturating_add(delegate.delegation_budget()) >= original.delegation_budget {
            return Ok(fail("delegation budget exhausted"));
        }
        if let Some(denial) = agents::check_limits(engine, &caller, delegate.delegation_budget())
            .map_err(agents::tool_error)?
        {
            return Ok(fail(&denial.message));
        }
        let mut facts = saved.facts.clone();
        facts.permissions = *delegate
            .spec
            .permissions
            .value(delegate.selections.permissions.as_ref());
        let initial = change(&facts, None);
        let effective = delegate
            .compile(
                &resources.registry,
                resources.policy.as_ref(),
                &[(4, ContextEvent::Facts(initial.clone()))],
                vec![],
                false,
            )
            .map_err(|e| e.to_string())?
            .snapshot;
        let created = Creation {
            term: 1,
            by: resources.actor.clone(),
            spec: delegate.spec_hash.clone(),
            selections: delegate.selections.clone(),
            effective,
        };
        let mut relations = crate::Agent::bind(delegate.clone());
        relations.call = Some(ctx.call_id.clone());
        relations.returns_to = Some(caller.id.clone());
        relations.workflow = crate::Agent::assignment(&caller)
            .and_then(|s| s.workflow)
            .map(|w| crate::Binding {
                executor: false,
                ..w
            });
        if let Err(denial) = engine.host().authorize_spawn(&caller, &mut relations) {
            return Ok(fail(&denial.message));
        }
        if relations.config != *delegate
            || relations.returns_to.as_deref() != Some(caller.id.as_str())
        {
            return Ok(fail("host changed the authorized delegation"));
        }
        let id = agents::derived("agent", &caller.id, &ctx.call_id);
        let assignment = Delivery::new(
            agents::incoming("assignment", task, sources::PARENT).map_err(agents::tool_error)?,
            sources::PARENT,
        );
        let mut entries = vec![
            NewEntry::new(CREATED, CREATED, json!(created)),
            NewEntry::new("fact:4", FACT, json!(initial)),
        ];
        entries.extend(
            Append::delivery(&id, &assignment)
                .map_err(agents::tool_error)?
                .entries,
        );
        let spec = crate::entries::kinds::SPEC;
        let child = agents::creation(
            &id,
            &caller,
            Kind::Agent,
            NewEntry::new(spec, spec, json!(relations)),
            entries,
        );
        let handle = Pending {
            handle: id.clone(),
            kind: Kind::Agent.as_str().into(),
            detail: json!({"role":role}),
        };
        Ok(ToolOutcome::pending("Agent started", handle)
            .with_result(
                json!({"sub_agent_id":id,"role":role,"task":task,"status":"pending"})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .with_append(child))
    }
}

/// Application catalogs may depend on the current workflow assignment.
/// Commit their definition and resolution under the same hold and parent
/// admission checks as the request itself.
pub(crate) struct Journal {
    pub definitions: Vec<NewEntry>,
    pub entries: Vec<NewEntry>,
}
impl Engine {
    pub(crate) fn journal_config(
        &self,
        position: u64,
        term: u64,
        resources: &Resources,
        snapshot: &Resolution,
        previous: Option<&Configuration>,
        delta: Option<FactChange>,
    ) -> Result<Journal, Error> {
        let config = &resources.config;
        let mut definitions = vec![];
        let mut entries = vec![];
        if previous.is_none() {
            let start = NewEntry::conversation(
                None,
                Metadata::from([("kind".into(), "definitions".into())]),
            );
            let definition = NewEntry::new(
                format!("spec:{}", config.spec_hash),
                DEFINITION,
                json!(config.spec),
            );
            let query = syzygy_runtime_storage::Query::conversation(self.workspace(), DEFINITIONS);
            let ids = [start.id.as_str(), definition.id.as_str()];
            let found = self.log().read(&query.ids(&ids))?;
            for row in [start, definition] {
                if let Some(existing) = found.iter().find(|entry| entry.id == row.id) {
                    if !existing.matches(&row) {
                        return Err(Error::Conflict("inconsistent spec ledger".into()));
                    }
                } else {
                    definitions.push(row)
                }
            }
            let creation = Creation {
                by: resources.actor.clone(),
                term,
                spec: config.spec_hash.clone(),
                selections: config.selections.clone(),
                effective: snapshot.clone(),
            };
            entries.push(NewEntry::new(
                format!("{CREATED}:{position}"),
                CREATED,
                json!(creation),
            ));
        }
        if let Some(delta) = delta {
            entries.push(NewEntry::new(
                format!("fact:{position}"),
                FACT,
                json!(delta),
            ));
        }
        if previous.and_then(|p| p.last_request.as_ref()) != Some(snapshot) {
            entries.push(NewEntry::new(
                format!("{RESOLVED}:{position}"),
                RESOLVED,
                json!(snapshot),
            ));
        }
        Ok(Journal {
            definitions,
            entries,
        })
    }

    /// Change a recorded application assignment against the live, actor-bound catalog.
    pub fn change_assignment(
        &self,
        id: &str,
        expected: u64,
        candidate: &AgentConfig,
        actor: &str,
    ) -> Result<(), Error> {
        let conversation = self.conversation(id)?;
        let current = self.configuration_at(id, expected)?;
        let resources = self
            .host()
            .resources(&conversation, Some(&current))
            .map_err(Error::host)?;
        self.change_config(
            id,
            expected,
            candidate,
            &Authority {
                actor,
                registries: &resources.registry,
                policy: resources.policy.as_ref(),
            },
        )
    }
    /// Reconstruct the immutable definition used by an embedded assignment.
    pub fn assignment_config(&self, id: &str, through: u64) -> Result<AgentConfig, Error> {
        // Creation precedes the initial facts in the same append. This read is
        // valid at that exact position, without reading beyond the caller’s cutoff.
        let entries = self.entries(
            id,
            Window {
                kinds: &[CREATED, CHANGED],
                before: through.checked_add(1),
                newest_first: true,
                ..Default::default()
            },
        )?;
        // The newest selections, on the newest definition.
        let mut selections = None;
        for entry in entries {
            let spec = if entry.kind == CREATED {
                let creation: Creation = record(entry.body)?;
                selections.get_or_insert(creation.selections);
                Some(creation.spec)
            } else {
                let change: Change = record(entry.body)?;
                selections.get_or_insert(change.selections);
                change.spec
            };
            if let Some(spec) = spec {
                let selections = selections.unwrap_or_default();
                return self.recorded_assignment(&spec, selections);
            }
        }
        Err(Error::NotFound(format!("configuration for {id}")))
    }
}
