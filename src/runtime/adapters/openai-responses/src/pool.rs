//! A per-store LRU of Responses clients. Entries hold no reusable grant.
//! Eviction drops idle connections without invalidating active readers.
use super::{Backend, ChatGpt, Error, native::MAX_IDLE};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Instant,
};

const CAPACITY: usize = 8;

struct Entry {
    client: Arc<ChatGpt>,
    scope: String,
    model: String,
    chat: String,
    used: Instant,
}

#[derive(Default)]
pub(super) struct Clients(Mutex<VecDeque<Entry>>);

impl Clients {
    pub(super) fn clear(&self, backend: Backend) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|e| e.client.backend != backend);
    }

    pub(super) fn get(
        &self,
        backend: Backend,
        scope: &str,
        model: &str,
        chat: &str,
    ) -> Result<Arc<ChatGpt>, Error> {
        let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|e| e.used.elapsed() < MAX_IDLE);
        let existing = entries
            .iter()
            .position(|e| {
                e.client.backend == backend
                    && e.scope == scope
                    && e.model == model
                    && e.chat == chat
            })
            .and_then(|i| entries.remove(i));
        let client = match existing {
            Some(entry) if entry.client.native.reusable() => entry.client,
            _ => Arc::new(ChatGpt::for_backend(backend)?),
        };
        if entries.len() >= CAPACITY {
            entries.pop_front();
        }
        entries.push_back(Entry {
            client: client.clone(),
            scope: scope.into(),
            model: model.into(),
            chat: chat.into(),
            used: Instant::now(),
        });
        Ok(client)
    }
}
