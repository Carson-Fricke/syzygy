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
    pub application: bool,
    pub by: String,
    pub spec: SpecHash,
    selections: Box<ParameterSelections>,
    pub effective: Resolution,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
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
            application: false,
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
        let hash = format!("spec:{}", creation.spec);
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
        if config.spec_hash != creation.spec {
            return Err(Error::Invalid("spec content hash mismatch".into()));
        }
        config.selections = creation.selections;
        config.validate()?;
        let mut effective = creation.effective;
        let mut last_request: Option<Resolution> = None;
        let mut facts = None;
        let mut events = vec![];
        let mut outputs = BTreeMap::new();
        for entry in entries {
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
                    config.selections = change.selections;
                    config.validate()?;
                    effective = change.effective;
                }
                FACT => {
                    let change: FactChange = record(entry.body)?;
                    facts = Some(change.facts.clone());
                    events.push((entry.position, ContextEvent::Facts(change)));
                }
                RESOLVED => {
                    let resolution: Resolution = record(entry.body)?;
                    if let Some(old) = &last_request
                        && let Some(notice) = old.notice(&resolution)
                    {
                        events.push((entry.position, ContextEvent::Notice(notice)));
                    }
                    effective = resolution.clone();
                    last_request = Some(resolution);
                }
                _ => {}
            }
        }
        Ok(Configuration {
            position,
            config,
            effective,
            last_request,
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
        if expected != current.position || candidate.spec_hash != current.config.spec_hash {
            return Err(Error::Conflict("stale configuration or wrong spec".into()));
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

impl Registration {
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
/// Providers are opened after composition and must match the selected account.
pub struct Resources {
    pub actor: String,
    pub registry: Arc<Registries>,
    pub policy: Arc<dyn HostPolicy>,
    pub providers: Vec<Arc<dyn syzygy_runtime_contracts::model::Provider>>,
}
impl Configuration {
    pub fn prepare(&self, resources: &Resources) -> Result<Prepared, ConfigError> {
        let compile = |events: &[_]| {
            self.config.compile(
                &resources.registry,
                resources.policy.as_ref(),
                events,
                vec![],
                false,
            )
        };
        let prepared = compile(&self.events)?;
        resources
            .policy
            .check_actor(&resources.actor)
            .map_err(|s| Layer::Host.rejects(s))?;
        if let Some(previous) = &self.last_request
            && let Some(notice) = previous.notice(&prepared.snapshot)
        {
            let mut events = self.events.clone();
            events.push((self.position + 1, ContextEvent::Notice(notice)));
            return compile(&events);
        }
        Ok(prepared)
    }
    pub fn metadata(&self) -> &Value {
        &self.config.spec.metadata
    }
}
impl Engine {
    pub(crate) fn recover_tools(
        &self,
        conversation: &crate::Conversation,
        through: u64,
    ) -> Result<Arc<crate::ToolSet>, crate::HostError> {
        let recorded = self.configuration_at(&conversation.id, through)?;
        let resources = self.host().resources(conversation, &recorded)?;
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
            .configuration_at(&self.conversation, request.through)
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
            .resources(&caller, &saved)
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
            application: false,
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
    pub(crate) fn journal_assignment(
        &self,
        position: u64,
        config: &AgentConfig,
        snapshot: &AssignmentSnapshot,
        previous: Option<&AssignmentSnapshot>,
        delta: Option<FactChange>,
    ) -> Result<Journal, Error> {
        let mut definitions = vec![];
        let mut entries = vec![];
        if previous.is_none_or(|p| p.spec != snapshot.spec) {
            let start = NewEntry::conversation(
                None,
                Metadata::from([("kind".into(), "definitions".into())]),
            );
            let definition = NewEntry::new(
                format!("spec:{}", snapshot.spec),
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
                by: snapshot.actor.clone(),
                application: true,
                spec: snapshot.spec.clone(),
                selections: config.selections.clone(),
                effective: snapshot.effective.clone(),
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
        if previous.is_none_or(|p| p.effective != snapshot.effective) {
            entries.push(NewEntry::new(
                format!("{RESOLVED}:{position}"),
                RESOLVED,
                json!(snapshot.effective),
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
        let catalog = self.host().catalog(&conversation).map_err(Error::host)?;
        let registration = self
            .host()
            .register(&conversation, &catalog, Some(candidate))
            .map_err(Error::host)?;
        self.change_config(
            id,
            expected,
            candidate,
            &Authority {
                actor,
                registries: &registration.registry,
                policy: registration.policy.as_ref(),
            },
        )
    }
    /// Reconstruct the immutable definition used by an embedded assignment.
    pub fn assignment_config(&self, id: &str, through: u64) -> Result<AgentConfig, Error> {
        let mut history = self
            .entries(
                id,
                Window {
                    before: through.checked_add(1),
                    kinds: &[CREATED, CHANGED],
                    newest_first: true,
                    ..Default::default()
                },
            )?
            .into_iter();
        let mut selections = None;
        let creation: Creation = loop {
            let e = history
                .next()
                .ok_or_else(|| Error::NotFound(id.to_string()))?;
            if e.kind == CREATED {
                break record(e.body)?;
            }
            if selections.is_none() {
                selections = Some(record::<Change>(e.body)?.selections);
            }
        };
        let hash = format!("spec:{}", creation.spec);
        let definition = self
            .log()
            .read(
                &syzygy_runtime_storage::Query::conversation(self.workspace(), DEFINITIONS)
                    .ids(&[&hash]),
            )?
            .into_iter()
            .next()
            .ok_or_else(|| Error::NotFound(hash.clone()))?;
        let mut config = Arc::new(record::<AgentSpec>(definition.body)?).default_config();
        if config.spec_hash != creation.spec {
            return Err(Error::Invalid("spec content hash mismatch".into()));
        }
        config.selections = selections.unwrap_or(creation.selections);
        config.validate()?;
        Ok(config)
    }
}
