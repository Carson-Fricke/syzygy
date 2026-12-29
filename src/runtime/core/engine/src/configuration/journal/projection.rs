//! Reconstruct configuration as of a durable position, including cached folds.
use super::*;

impl Engine {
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
}
