//! Configuration events are append-only. Reads need only the log and never a live registry.
use super::*;
use crate::{
    Engine, Error, Window,
    entries::kinds::{CHECKPOINT, JOB, JOB_FINISHED, MODEL},
};
use serde_json::json;
use syzygy_runtime_storage::{Entry, LogError, Metadata, NewEntry, Query, Write};

mod assignments;
mod projection;
mod resources;
mod tools;
pub use resources::Resources;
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
}
