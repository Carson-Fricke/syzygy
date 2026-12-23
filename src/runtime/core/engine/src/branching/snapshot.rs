//! A durable cut belongs to an isolated workspace. Keep logical IDs stable
//! within the copy so tool correlations and workflow references stay valid.
use crate::{Engine, Error, FILE_KEY, Kind, entries, state::State};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use syzygy_runtime_storage::{CONVERSATION, NewEntry, Query, Write, file_hash};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DurableCheckpoint {
    version: u32,
    records: BTreeMap<String, Vec<NewEntry>>,
    files: BTreeMap<String, Vec<u8>>,
    host: Vec<u8>,
}

impl DurableCheckpoint {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        serde_json::to_vec(self).map_err(|e| Error::Invalid(e.to_string()))
    }

    /// Load a trusted host artifact after verifying its retained digest.
    pub fn decode(bytes: &[u8], digest: &str) -> Result<Self, Error> {
        if file_hash(bytes) != digest {
            return Err(Error::Invalid("checkpoint digest mismatch".into()));
        }
        let value: Self =
            serde_json::from_slice(bytes).map_err(|e| Error::Invalid(e.to_string()))?;
        if value.version != 1 || value.records.is_empty() {
            return Err(Error::Invalid("unsupported or empty checkpoint".into()));
        }
        Ok(value)
    }
    pub fn digest(&self) -> Result<String, Error> {
        Ok(file_hash(&self.encode()?))
    }
    pub fn host(&self) -> &[u8] {
        &self.host
    }
}

impl Engine {
    /// The host must pause admission, drain external work and supply its own
    /// versioned service and workspace state. Reject a moving or unsafe cut.
    pub fn durable_checkpoint(&self, host: Vec<u8>) -> Result<DurableCheckpoint, Error> {
        let _guard = self.branch_guard()?;
        let query = Query::workspace(self.workspace());
        let rows = self.log().read(&query)?;
        if rows.is_empty() {
            return Err(Error::Invalid("cannot snapshot an empty workspace".into()));
        }
        let mut holds = vec![];
        let mut records: BTreeMap<String, Vec<NewEntry>> = BTreeMap::new();
        let mut files = BTreeMap::new();
        let mut states = BTreeMap::new();
        for row in &rows {
            if row.kind == CONVERSATION
                && row
                    .metadata
                    .get("kind")
                    .and_then(|s| Kind::from_name(s))
                    .is_some()
            {
                let key = entries::hold_key(self.workspace(), &row.conversation);
                holds.push(
                    self.log()
                        .hold_in(self.workspace(), &key)?
                        .ok_or_else(|| Error::Conflict("active turn at checkpoint".into()))?,
                );
                states.insert(&row.conversation, State::default());
            }
            if let Some(state) = states.get_mut(&row.conversation) {
                state.apply(row)?;
            }
            for digest in row
                .metadata
                .keys()
                .filter_map(|key| key.strip_prefix(FILE_KEY))
            {
                if !files.contains_key(digest) {
                    let bytes = self.file(digest)?.ok_or_else(|| {
                        Error::NotFound(format!("checkpoint attachment {digest}"))
                    })?;
                    if file_hash(&bytes) != digest {
                        return Err(Error::Invalid("attachment digest mismatch".into()));
                    }
                    files.insert(digest.to_owned(), bytes);
                }
            }
            let items = records.entry(row.conversation.clone()).or_default();
            if row.position != items.len() as u64 + 1 {
                return Err(Error::Conflict("incomplete checkpoint history".into()));
            }
            items.push(NewEntry {
                id: row.id.clone(),
                kind: row.kind.clone(),
                answers: row.answers.clone(),
                metadata: row.metadata.clone(),
                body: row.body.clone(),
            });
        }
        for state in states.values() {
            if !state.open_runs().is_empty()
                || !state.open_calls().is_empty()
                || state.unstarted().is_some()
                || state.awaited.iter().any(|a| {
                    !a.answered && !["agent", "workflow"].contains(&a.awaiting.kind.as_str())
                })
            {
                return Err(Error::Conflict("unsettled work at checkpoint".into()));
            }
        }
        if holds.iter_mut().any(|h| !h.alive()) || rows != self.log().read(&query)? {
            return Err(Error::Conflict(
                "workspace changed during checkpoint".into(),
            ));
        }
        Ok(DurableCheckpoint {
            version: 1,
            records,
            files,
            host,
        })
    }

    /// Restore only into a fresh private namespace before enabling workers.
    pub fn restore(&self, snapshot: &DurableCheckpoint) -> Result<(), Error> {
        let mut hold = self.branch_guard()?;
        if !self
            .log()
            .read(&Query::workspace(self.workspace()).limit(1))?
            .is_empty()
        {
            return Err(Error::Conflict(
                "restore requires an empty workspace".into(),
            ));
        }
        for (digest, bytes) in &snapshot.files {
            if file_hash(bytes) != *digest {
                return Err(Error::Invalid("invalid snapshot attachment".into()));
            }
            self.file_store()?.put(self.workspace(), digest, bytes)?;
        }
        let writes: Vec<_> = snapshot
            .records
            .iter()
            .map(|(id, rows)| Write {
                conversation: id,
                after: Some(0),
                entries: rows,
            })
            .collect();
        self.log()
            .append_held(self.workspace(), &writes, &mut hold)?;
        Ok(())
    }
}
