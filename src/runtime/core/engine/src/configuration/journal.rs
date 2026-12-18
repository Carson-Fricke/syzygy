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
    pub spec: SpecHash,
    selections: ParameterSelections,
    pub effective: Resolution,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    selections: ParameterSelections,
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
        Ok(config
            .compile(self.registries, self.policy, events, vec![], false)?
            .snapshot)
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
            spec: config.spec_hash.clone(),
            selections: config.selections.clone(),
            effective,
        };
        let definitions = [
            NewEntry::conversation(
                None,
                Metadata::from([("kind".into(), "definitions".into())]),
            ),
            NewEntry::new(
                format!("spec:{}", config.spec_hash),
                DEFINITION,
                json!(config.spec),
            ),
        ];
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
        // A log append may create or join entries but cannot mix them.
        // Retry only a competing insertion of a previously absent spec or header.
        let query = syzygy_runtime_storage::Query::conversation(self.workspace(), DEFINITIONS);
        let ids = [definitions[0].id.as_str(), definitions[1].id.as_str()];
        let mut known = 0;
        loop {
            let found = self.log().read(&query.ids(&ids))?;
            if found.len() < known
                || found
                    .iter()
                    .any(|entry| !definitions.iter().any(|expected| entry.matches(expected)))
            {
                return Err(Error::Conflict("inconsistent spec ledger".into()));
            }
            let mut writes = vec![Write {
                conversation: id,
                after: Some(0),
                entries: &start,
            }];
            if found.len() < 2 {
                writes.push(Write {
                    conversation: DEFINITIONS,
                    after: None,
                    entries: &definitions[found.len()..],
                });
            }
            match self.log().append(self.workspace(), &writes) {
                Ok(_) => return Ok(()),
                Err(syzygy_runtime_storage::LogError::Reused)
                    if found.len() < 2
                        && self.log().read(&query.ids(&ids))?.len() > found.len() =>
                {
                    known = found.len() + 1
                }
                Err(error) => return Err(error.into()),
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
        let mut entries = entries.into_iter();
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
                        && (old.tools != resolution.tools
                            || old.resolved.harness != resolution.resolved.harness)
                    {
                        events.push((
                            entry.position,
                            ContextEvent::Notice(Notice::ToolsChanged {
                                from: old.resolved.harness.profile.clone(),
                                to: resolution.resolved.harness.profile.clone(),
                            }),
                        ));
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
        self.log().append(
            self.workspace(),
            &[Write {
                conversation: id,
                after: Some(expected),
                entries: &entries,
            }],
        )?;
        Ok(())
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

/// Registry objects bound to the actor and the workspace of the request.
/// Providers are opened after composition and must match the selected account.
pub struct Resources {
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
        if let Some(previous) = &self.last_request
            && (previous.tools != prepared.snapshot.tools
                || previous.resolved.harness != prepared.snapshot.resolved.harness)
        {
            let mut events = self.events.clone();
            events.push((
                self.position + 1,
                ContextEvent::Notice(Notice::ToolsChanged {
                    from: previous.resolved.harness.profile.clone(),
                    to: prepared.snapshot.resolved.harness.profile.clone(),
                }),
            ));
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
