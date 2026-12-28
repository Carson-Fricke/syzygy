//! A per-store pool of Responses clients. Entries hold no reusable grant.
//! Eviction drops idle connections without invalidating active readers.
use super::{Backend, ChatGpt, Error, native::MAX_IDLE};
use std::sync::Arc;
use syzygy_provider_http::idle::Idle;

const CAPACITY: usize = 8;

struct Entry {
    client: Arc<ChatGpt>,
    scope: String,
    model: String,
    chat: String,
}

pub(super) struct Clients(Arc<Idle<Entry>>);

impl Default for Clients {
    fn default() -> Self {
        Self(Idle::new(CAPACITY, MAX_IDLE))
    }
}

impl Clients {
    pub(super) fn clear(&self, backend: Backend) {
        self.0.discard(|entry| entry.client.backend == backend);
    }

    pub(super) fn get(
        &self,
        backend: Backend,
        scope: &str,
        model: &str,
        chat: &str,
    ) -> Result<Arc<ChatGpt>, Error> {
        let existing = self.0.take(|entry| {
            entry.client.backend == backend
                && entry.scope == scope
                && entry.model == model
                && entry.chat == chat
        });
        let client = match existing {
            Some(entry) if entry.client.native.reusable() => entry.client,
            _ => Arc::new(ChatGpt::for_backend(backend)?),
        };
        // The entry shares the client, so reopening the chat renews its time.
        self.0.put(Entry {
            client: client.clone(),
            scope: scope.into(),
            model: model.into(),
            chat: chat.into(),
        });
        Ok(client)
    }
}
