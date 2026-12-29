//! Persist and reconstruct embedded application assignments.
use super::*;

impl Engine {
    pub(super) fn recorded_assignment(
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
