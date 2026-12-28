//! Bounded, reconstructible views over an append-only conversation. Never
//! hold a cache lock across log I/O or host callbacks. Concurrent readers may
//! rebuild the same snapshot, but cannot observe a partially folded view.
use crate::{Engine, Error};
use indexmap::IndexMap;
use std::{
    hash::Hash,
    sync::{Arc, Mutex, PoisonError},
};
use syzygy_runtime_storage::{Entry, Query, Revision};

pub(crate) struct Recent<K, V>(Mutex<IndexMap<K, V>>);
impl<K, V> Default for Recent<K, V> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}
impl<K: Hash + Eq, V> Recent<K, V> {
    pub fn take(&self, key: &K) -> Option<V> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .shift_remove(key)
    }
    pub fn put(&self, key: K, value: V) {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        map.shift_remove(&key);
        // Retain active conversations only. The log always owns the data.
        if map.len() >= 32 {
            map.shift_remove_index(0);
        }
        map.insert(key, value);
    }
}

pub(crate) type Prefix = Arc<[crate::StoredMessage]>;
#[derive(Default)]
pub(crate) struct Projections {
    pub state: Projection<crate::state::State>,
    pub configuration: Projection<Option<crate::configuration::Configuration>>,
    pub workflow: Projection<crate::workflows::Ledger>,
    pub prefixes: Recent<(String, u64, u64), Prefix>,
}
#[derive(Default)]
pub(crate) struct Projection<T>(Recent<String, (Revision, Arc<T>)>);

impl<T: Default + Clone> Projection<T> {
    /// Load a consistent prefix, applying only newly committed rows. Reads
    /// after the observed cut belong to the next pass. A replaced stream
    /// cannot inherit a projection of the deleted one.
    pub fn read(
        &self,
        engine: &Engine,
        id: &str,
        kinds: &[&str],
        apply: impl FnOnce(&mut T, Vec<Entry>, &Revision) -> Result<(), Error>,
    ) -> Result<Arc<T>, Error> {
        self.read_through(
            engine,
            id,
            u64::MAX,
            Query::conversation(engine.workspace(), id).kinds(kinds),
            apply,
        )
    }

    /// A historical read may use an earlier snapshot, but must never roll
    /// the current view backward or expose rows past the requested position.
    pub fn read_through(
        &self,
        engine: &Engine,
        id: &str,
        through: u64,
        query: Query<'_>,
        apply: impl FnOnce(&mut T, Vec<Entry>, &Revision) -> Result<(), Error>,
    ) -> Result<Arc<T>, Error> {
        let head = engine
            .log()
            .revision(engine.workspace(), id)?
            .ok_or_else(|| Error::NotFound(format!("conversation {id:?}")))?;
        let key = id.to_owned();
        let cached = self.0.take(&key).filter(|(old, _)| {
            old.generation == head.generation && (old.position < head.position || *old == head)
        });
        let end = through.min(head.position);
        let cached = if end < head.position {
            let usable = cached
                .as_ref()
                .filter(|(old, _)| old.position <= end)
                .cloned();
            if let Some(current) = cached {
                self.0.put(key.clone(), current);
            }
            usable
        } else {
            cached
        };
        let (after, mut data) = cached
            .map(|(old, value)| (old.position, value))
            .unwrap_or_default();
        if after != end {
            let query = query.after(after).before(end.saturating_add(1));
            let entries = engine.log().read(&query)?;
            // Replacement-capable stores may have deleted and recreated the
            // stream between reads. Never join different generations.
            if head.generation != 0
                && engine
                    .log()
                    .revision(engine.workspace(), id)?
                    .is_none_or(|current| {
                        current.generation != head.generation || current.position < head.position
                    })
            {
                return Err(Error::Lost);
            }
            apply(Arc::make_mut(&mut data), entries, &head)?;
        }
        if end == head.position {
            self.0.put(key, (head, data.clone()));
        }
        Ok(data)
    }
}
