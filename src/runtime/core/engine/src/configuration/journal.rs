//! Configuration events are append-only. Reads need only the log and never a live registry.
use super::*;
use crate::{
    Engine, Error, Window,
    entries::kinds::{CHECKPOINT, JOB, JOB_FINISHED, MODEL},
};
use serde_json::json;
use syzygy_runtime_storage::{Entry, LogError, Metadata, NewEntry, Query, Write};

pub const DEFINITIONS: &str = "syzygy:specs";
pub const DEFINITION: &str = "agent.spec";
pub const CREATED: &str = "config.created";
pub const CHANGED: &str = "config.changed";
const PERMISSIONS_ONLY: &str = "permissions";

/// Permission changes invalidate tool bindings without discarding an in-flight reply.
pub(crate) fn permissions_only(entry: &Entry) -> bool {
    entry
        .metadata
        .get("scope")
        .is_some_and(|v| v == PERMISSIONS_ONLY)
}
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
    /// Where each job writes its output, for the notice when it ends.
    outputs: BTreeMap<String, PathBuf>,
    /// The newest request, while the entries right behind it are read.
    request: Option<Landed>,
}

/// A request lands with the changes it carries right behind it. They belong
/// where it starts, before its reply.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Landed {
    start: u64,
    next: u64,
}

/// The entries a configuration is read from.
const FOLDED: &[&str] = &[
    CREATED,
    CHANGED,
    FACT,
    RESOLVED,
    MODEL,
    JOB,
    JOB_FINISHED,
    CHECKPOINT,
];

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

/// The entries that save `configs` in the shared ledger.
fn definitions(configs: &[&AgentConfig]) -> Vec<NewEntry> {
    let kind = Metadata::from([("kind".into(), "definitions".into())]);
    let mut entries = vec![NewEntry::conversation(None, kind)];
    for config in configs {
        let key = format!("spec:{}", config.spec_hash);
        if !entries.iter().any(|entry| entry.id == key) {
            entries.push(NewEntry::new(key, DEFINITION, json!(config.spec)));
        }
    }
    entries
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
        facts: Facts,
        authority: &Authority<'_>,
    ) -> Result<(), Error> {
        self.configured_root(id, config, facts, authority, Metadata::new(), None)
    }

    pub(crate) fn configured_root(
        &self,
        id: &str,
        config: &AgentConfig,
        mut facts: Facts,
        authority: &Authority<'_>,
        mut metadata: Metadata,
        hold: Option<&mut syzygy_runtime_storage::Hold>,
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
        metadata.insert("kind".into(), "chat".into());
        metadata.insert("actor".into(), authority.actor.into());
        let start = [
            NewEntry::conversation(None, metadata),
            NewEntry::new(CREATED, CREATED, json!(created)),
            NewEntry::new("fact:3", FACT, json!(initial)),
        ];
        self.append_config(id, 0, &start, config, authority, hold)
    }
    fn append_config(
        &self,
        id: &str,
        position: u64,
        entries: &[NewEntry],
        config: &AgentConfig,
        authority: &Authority<'_>,
        mut hold: Option<&mut syzygy_runtime_storage::Hold>,
    ) -> Result<(), Error> {
        // Keep every referenced definition in the same atomic write as the parent.
        let mut referenced = vec![];
        let mut pending = vec![config];
        let mut seen = BTreeSet::new();
        while let Some(c) = pending.pop() {
            if !seen.insert(c.version()) {
                continue;
            }
            if c != config {
                authority.validate(c, &[])?;
            }
            referenced.push(c);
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
        let mut missing = self.unsaved(definitions(&referenced))?;
        loop {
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
            let result = match hold.as_deref_mut() {
                Some(guard) => self.log().append_held(self.workspace(), &writes, guard),
                None => self.log().append(self.workspace(), &writes),
            };
            match result {
                Ok(_) => return Ok(()),
                Err(LogError::Reused) => missing = self.still_unsaved(missing)?,
                Err(err) => return Err(err.into()),
            }
        }
    }

    /// Those of `definitions` the shared ledger doesn't hold yet.
    fn unsaved(&self, mut definitions: Vec<NewEntry>) -> Result<Vec<NewEntry>, Error> {
        let ids: Vec<_> = definitions.iter().map(|d| d.id.as_str()).collect();
        let query = Query::conversation(self.workspace(), DEFINITIONS);
        let found = self.log().read(&query.ids(&ids))?;
        if found
            .iter()
            .any(|entry| !definitions.iter().any(|d| entry.matches(d)))
        {
            return Err(Error::Conflict("inconsistent spec ledger".into()));
        }
        definitions.retain(|d| !found.iter().any(|entry| entry.id == d.id));
        Ok(definitions)
    }

    /// The definitions left to save after an append reused an id. Another
    /// conversation can save shared ones between the lookup and the append;
    /// when none of these was, the append reused another id.
    pub(crate) fn still_unsaved(&self, definitions: Vec<NewEntry>) -> Result<Vec<NewEntry>, Error> {
        let count = definitions.len();
        if count > 0 {
            let left = self.unsaved(definitions)?;
            if left.len() < count {
                return Ok(left);
            }
        }
        Err(LogError::Reused.into())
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
                &Query::conversation(self.workspace(), DEFINITIONS)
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

    pub fn current_configuration(&self, id: &str) -> Result<Option<Configuration>, Error> {
        let state = crate::state::local(self, id)?;
        if state.configuration_term != Some(self.conversation(id)?.term) {
            return Ok(None);
        }
        self.configuration_at(id, state.newest).map(Some)
    }

    pub fn configuration_at(&self, id: &str, through: u64) -> Result<Configuration, Error> {
        self.with_configuration_at(id, through, Clone::clone)
    }

    /// Inspect a configuration without copying its accumulated context events
    /// and job records. No projection lock is held while the reader runs.
    pub fn with_configuration_at<T>(
        &self,
        id: &str,
        through: u64,
        read: impl FnOnce(&Configuration) -> T,
    ) -> Result<T, Error> {
        // Settings only need the position of a request or checkpoint. Never
        // pull its provider audit or summary into the configuration fold.
        let query = Query::conversation(self.workspace(), id)
            .kinds(FOLDED)
            .omit_bodies(&[MODEL, CHECKPOINT]);
        let saved = self.0.views.configuration.read_through(
            self,
            id,
            through,
            query,
            |current, entries, head| {
                let start = entries.iter().rposition(|e| e.kind == CREATED);
                let mut entries = entries.into_iter().skip(start.unwrap_or(0));
                if start.is_some() {
                    *current = Some(self.created(entries.next(), entries.next())?);
                }
                if let Some(current) = current {
                    for entry in entries {
                        self.apply(current, entry)?;
                    }
                    current.position = through.min(head.position);
                }
                Ok(())
            },
        )?;
        saved
            .as_ref()
            .as_ref()
            .map(read)
            .ok_or_else(|| Error::NotFound(format!("configuration for {id}")))
    }

    /// The configuration a conversation or an agent's term starts with. Its
    /// first facts land right behind its creation.
    fn created(
        &self,
        creation: Option<Entry>,
        facts: Option<Entry>,
    ) -> Result<Configuration, Error> {
        let (Some(creation), Some(facts)) = (creation, facts.filter(|e| e.kind == FACT)) else {
            return Err(Error::Invalid("missing initial facts".into()));
        };
        let creation: Creation = record(creation.body)?;
        let change: FactChange = record(facts.body)?;
        Ok(Configuration {
            position: facts.position,
            config: self.recorded_assignment(&creation.spec, creation.selections)?,
            effective: creation.effective,
            last_request: None,
            requested: None,
            facts: change.facts.clone(),
            events: vec![(1, ContextEvent::Facts(change))],
            outputs: BTreeMap::new(),
            request: None,
        })
    }

    /// Carry a configuration past one more of its entries.
    fn apply(&self, current: &mut Configuration, entry: Entry) -> Result<(), Error> {
        let at = entry.position;
        current.request = match (entry.kind.as_str(), current.request) {
            (MODEL, _) => Some(Landed {
                start: at,
                next: at + 1,
            }),
            (FACT | RESOLVED, Some(request)) if request.next == at => Some(Landed {
                next: at + 1,
                ..request
            }),
            _ => None,
        };
        let position = current.request.map_or(at, |request| request.start);
        match entry.kind.as_str() {
            JOB => {
                let job: crate::Job = record(entry.body)?;
                if let Some(path) = job.detail.get("output").and_then(Value::as_str) {
                    current.outputs.insert(job.id, PathBuf::from(path));
                }
            }
            JOB_FINISHED => {
                let end: crate::JobEnd = record(entry.body)?;
                let notice = Notice::JobEnded {
                    output: current.outputs.get(&end.id).cloned(),
                    job: end.id,
                    status: if end.ok {
                        JobStatus::Succeeded
                    } else {
                        JobStatus::Failed
                    },
                };
                current.events.push((at, ContextEvent::Notice(notice)));
            }
            CHANGED => {
                let change: Change = record(entry.body)?;
                if let Some(spec) = &change.spec {
                    current.config = self.recorded_assignment(spec, change.selections)?;
                } else {
                    current.config.selections = change.selections;
                    current.config.validate()?;
                }
                current.effective = change.effective;
            }
            FACT => {
                let change: FactChange = record(entry.body)?;
                current.facts = change.facts.clone();
                current.events.push((position, ContextEvent::Facts(change)));
            }
            RESOLVED => {
                let resolution: Resolution = record(entry.body)?;
                if let (Some(old), Some(was)) = (&current.last_request, &current.requested) {
                    let events = &mut current.events;
                    old.follow(was, &resolution, &current.config, position, events);
                }
                current.effective = resolution.clone();
                current.last_request = Some(resolution);
                current.requested = Some(current.config.clone());
            }
            // The context starts over from the checkpoint, so later
            // requests begin with the settings in force.
            CHECKPOINT => current.events.retain(|(_, event)| {
                !matches!(
                    event,
                    ContextEvent::Reasoning { .. } | ContextEvent::Guidance { .. }
                )
            }),
            _ => {}
        }
        Ok(())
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
        let mut changed =
            NewEntry::new(format!("{CHANGED}:{}", expected + 1), CHANGED, json!(event));
        if current.config.differs_only_in_permissions(candidate) {
            changed = changed.with("scope", PERMISSIONS_ONLY);
        }
        let mut entries = vec![changed];
        if !delta.changed.is_empty() {
            entries.push(NewEntry::new(
                format!("fact:{}", expected + 2),
                FACT,
                json!(delta),
            ))
        }
        self.append_config(id, expected, &entries, candidate, authority, None)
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
        // The last request can predate an already accepted change of model
        // or tools. Don't attribute it to a later policy or request option.
        let context_settings = |config: &AgentConfig| {
            config
                .reset(Field::Permissions)?
                .reset(Field::Reasoning)?
                .reset(Field::Speed)
        };
        if current.config != *candidate
            && current.effective.resolved.binding == next.resolved.binding
            && context_settings(&current.config)? == context_settings(candidate)?
        {
            let before = authority.validate(&current.config, &current.events)?;
            return Ok(before.reprocessing(&current.config, &next, candidate));
        }
        if current.last_request.is_none()
            && matches!(
                self.conversation(id)?.relationship()?,
                Some(crate::Parent::Fork { .. })
            )
        {
            return Ok(current
                .effective
                .reprocessing(&current.config, &next, candidate));
        }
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
        executor: bool,
    ) -> Result<(Compilation, Option<FactChange>), ConfigError> {
        let mut events = previous.map(|c| c.events.clone()).unwrap_or_default();
        let delta = change(&self.facts, previous.map(|c| &c.facts));
        let delta = (!delta.changed.is_empty()).then_some(delta);
        if let Some(change) = &delta {
            let at = if previous.is_none() { 1 } else { through + 1 };
            events.push((at, ContextEvent::Facts(change.clone())));
        }
        let compile = |events: &[_]| {
            self.config.compile(
                &self.registry,
                self.policy.as_ref(),
                events,
                vec![],
                executor && self.registry.phase_completion.is_some(),
            )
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
impl Resources {
    /// The entries a delegated agent's configuration starts with: the
    /// caller's facts under the delegate's own permissions.
    pub(crate) fn delegated(
        &self,
        delegate: &AgentConfig,
        facts: &Facts,
        term: u64,
        position: u64,
    ) -> Result<Vec<NewEntry>, ConfigError> {
        let mut facts = facts.clone();
        facts.permissions = *delegate
            .spec
            .permissions
            .value(delegate.selections.permissions.as_ref());
        let initial = change(&facts, None);
        let effective = delegate
            .compile(
                &self.registry,
                self.policy.as_ref(),
                &[(position, ContextEvent::Facts(initial.clone()))],
                vec![],
                false,
            )?
            .snapshot;
        let created = Creation {
            term,
            by: self.actor.clone(),
            spec: delegate.spec_hash.clone(),
            selections: delegate.selections.clone(),
            effective,
        };
        Ok(vec![
            NewEntry::new(format!("{CREATED}:{term}"), CREATED, json!(created)),
            NewEntry::new(format!("fact:{position}"), FACT, json!(initial)),
        ])
    }
}
impl Configuration {
    pub fn prepare(&self, resources: &Resources) -> Result<Compilation, ConfigError> {
        if resources.config != self.config {
            return Err(Layer::Host.rejects("configuration changed"));
        }
        resources
            .compose(Some(self), self.position, false)
            .map(|(p, _)| p)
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
                &Query::conversation(self.workspace(), id)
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
        permissions_at: Option<u64>,
    ) -> Result<Arc<crate::ToolSet>, crate::HostError> {
        let recorded = match permissions_at {
            Some(at) => self.configuration_at(&conversation.id, at)?,
            None => self.request_configuration(&conversation.id, through)?,
        };
        let snapshot = recorded
            .last_request
            .as_ref()
            .ok_or("missing originating request configuration")?;
        // Keep the original offer. Only the policy and its delegate caps may
        // have changed since this model request was admitted.
        let snapshot = if permissions_at.is_some() {
            let next = &recorded.effective;
            if snapshot.resolved.binding != next.resolved.binding
                || snapshot.namespace != next.namespace
                || snapshot.tool_versions != next.tool_versions
            {
                return Err("permission update changed the offered tools".into());
            }
            next
        } else {
            snapshot
        };
        let resources = self.host().resources(conversation, Some(&recorded))?;
        resources.policy.check_actor(&resources.actor)?;
        let mut registry = (*resources.registry).clone();
        let binding = &snapshot.resolved.binding;
        registry.register_model(
            &binding.provider,
            &binding.account,
            snapshot.catalog.clone(),
        );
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
            registry.phase_completion.is_some()
                && crate::Agent::assignment(conversation)
                    .and_then(|a| a.workflow)
                    .is_some_and(|b| b.executor),
        )?;
        if &prepared.snapshot != snapshot {
            return Err("cannot recover original tool bindings".into());
        }
        Ok(prepared.handlers)
    }
}
impl crate::ToolContext {
    /// A single-purpose provider request on the same admitted binding.
    /// The caller supplies just its task, never the chat's transcript.
    pub fn hosted(
        &self,
        ability: syzygy_runtime_contracts::model::ProviderTool,
        task: String,
    ) -> Result<String, crate::ToolError> {
        use syzygy_runtime_contracts::model::{Frame, ModelItem, RequestOptions};
        let saved = self.configuration().map_err(|e| e.to_string())?;
        let offer = saved.last_request.as_ref().ok_or("missing tool request")?;
        if !offer
            .provider_model
            .support
            .provider_tools
            .contains(&ability.kind())
        {
            return Err("The selected model does not support this hosted tool.".into());
        }
        let conversation = self
            .engine
            .conversation(&self.conversation)
            .map_err(|e| e.to_string())?;
        let host = self.engine.host();
        let resources = host
            .resources(&conversation, Some(&saved))
            .map_err(|e| e.to_string())?;
        resources.policy.check_actor(&resources.actor)?;
        let model = resources
            .providers
            .get(&offer.resolved.binding)
            .ok_or("missing admitted provider")?;
        let options = RequestOptions {
            provider_model: Some(Arc::new(offer.provider_model.clone())),
            cancellation: model.options.cancellation.clone(),
            provider_tools: vec![ability],
            ..Default::default()
        };
        host.reserve_request(&conversation)
            .map_err(|e| e.to_string())?;
        let key = format!("hosted:{}", self.idempotency_key);
        let record = |id: String, kind: &str, body: Value| -> Result<(), crate::ToolError> {
            let entry = NewEntry::new(id, kind, body);
            self.engine
                .log()
                .append(
                    self.engine.workspace(),
                    &[Write {
                        conversation: &self.conversation,
                        after: None,
                        entries: &[entry],
                    }],
                )
                .map_err(|e| e.to_string())?;
            Ok(())
        };
        record(
            key.clone(),
            "hosted.request",
            json!({"call_id":self.call_id,"invocation":self.invocation,
            "model":offer.provider_model.id,"tool":self.tool}),
        )?;
        let result = (|| {
            let stream = model.provider.request(&[ModelItem::user(task)], &options)?;
            for frame in stream {
                if let Frame::Completed(reply) = frame? {
                    return Ok(reply);
                }
            }
            Err(syzygy_runtime_contracts::model::ProviderError::invalid(
                "Hosted tool returned no completed answer.",
            ))
        })();
        let (ok, usage, status) = match &result {
            Ok(reply) => (true, &reply.usage, None),
            Err(error) => (false, &error.usage, error.status),
        };
        record(
            format!("{key}:end"),
            "hosted.result",
            json!({"request":key,"call_id":self.call_id,"ok":ok,"usage":usage,"status":status,
           "cancelled":options.cancellation.as_ref().is_some_and(|signal|signal.cancelled())}),
        )?;
        result
            .map(|reply| reply.text)
            .map_err(|error| error.to_string().into())
    }

    /// The request's configuration at admission, independent of later changes.
    pub fn configuration(&self) -> Result<Configuration, Error> {
        let model = self
            .engine
            .log()
            .read(
                &Query::conversation(&self.workspace, &self.conversation)
                    .ids(&[&crate::ids::model(&self.invocation)]),
            )?
            .into_iter()
            .next()
            .ok_or_else(|| Error::NotFound(self.invocation.clone()))?;
        let request: crate::read::RequestStart = record(model.body)?;
        self.engine
            .request_configuration(&self.conversation, request.through)
    }

    /// Commit a workspace switch with the tool result. Other settings,
    /// especially the permission mode, are taken from the current log.
    pub fn change_workspace(
        &self,
        path: std::path::PathBuf,
        git: bool,
    ) -> Result<crate::Append, Error> {
        let current = self.engine.configuration_at(&self.conversation, u64::MAX)?;
        if self.configuration()?.facts.workspace != current.facts.workspace {
            return Err(Error::Conflict("workspace changed during the call".into()));
        }
        let mut next = current.facts.clone();
        next.workspace = path;
        next.git = git;
        let delta = change(&next, Some(&current.facts));
        Ok(crate::Append {
            conversation: self.conversation.clone(),
            entries: vec![NewEntry::new(
                format!("fact:{}", self.idempotency_key),
                FACT,
                json!(delta),
            )],
        })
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
        // A worker can offer a different, smaller delegation budget than
        // its parent. Journal any newly offered definitions with the request
        // that first references them, before a child can be dispatched.
        let last = previous.and_then(|c| c.last_request.as_ref());
        let mut referenced = Vec::new();
        if previous.is_none() {
            referenced.push(config);
        }
        for (role, version) in &snapshot.delegate_versions {
            if last.and_then(|s| s.delegate_versions.get(role)) != Some(version) {
                referenced.push(
                    resources
                        .registry
                        .delegates
                        .get(role)
                        .ok_or_else(|| Error::Invalid(format!("missing delegate {role}")))?,
                );
            }
        }
        let unsaved = if referenced.is_empty() {
            vec![]
        } else {
            self.unsaved(definitions(&referenced))?
        };
        let mut entries = vec![];
        if previous.is_none() {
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
        if last != Some(snapshot) {
            entries.push(NewEntry::new(
                format!("{RESOLVED}:{position}"),
                RESOLVED,
                json!(snapshot),
            ));
        }
        Ok(Journal {
            definitions: unsaved,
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
        // valid at that exact position, without reading beyond the callerâ€™s cutoff.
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
