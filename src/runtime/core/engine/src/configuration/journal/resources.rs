//! Build and refresh the authorized catalog for a request.
use super::*;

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
    pub(super) fn request_configuration(
        &self,
        id: &str,
        through: u64,
    ) -> Result<Configuration, Error> {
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
