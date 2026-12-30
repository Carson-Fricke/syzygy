//! A session tool catalog and a single authorized validation-to-execution path.
//!
//! Catalog registration and caller policy constrain which handler may run;
//! each tool's argument schema decides whether it runs; the host supplies the
//! handlers.

use std::collections::BTreeSet;

use indexmap::IndexMap;

mod dispatch;
mod json_recovery;
mod python;
mod reading;
mod schema;

pub use dispatch::{Certainty, Dispatched, Operation, Refusal, Registered, Settlement};
pub use json_recovery::{balanced_objects, first_document};
pub use reading::{
    IMAGE_TOKENS, PageError, TOKENIZER, TextPage, count_tokens, document_tokens, text_page,
};
pub use schema::{ArgumentSchema, SchemaError, Violation, render_violations};

/// A serial call is a barrier on both sides. Only inspect arguments if
/// there is another call with which the first could overlap.
pub fn batch_len<T>(items: &[T], independent: impl Fn(&T) -> bool) -> usize {
    if items.len() < 2 {
        return items.len();
    }
    items
        .iter()
        .take_while(|item| independent(item))
        .count()
        .max(1)
}

/// Run an independent group, returning results in submission order. A lone
/// call stays on the caller's thread, as do calls the OS can't spawn.
pub fn run_independent<T: Sync, R: Send>(items: &[T], call: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let Some((last, rest)) = items.split_last() else {
        return Vec::new();
    };
    std::thread::scope(|scope| {
        let call = &call;
        let workers: Vec<_> = rest
            .iter()
            .map(|item| {
                std::thread::Builder::new()
                    .name("independent tool".into())
                    .spawn_scoped(scope, move || call(item))
                    .map_err(|_| call(item))
            })
            .collect();
        let tail = call(last);
        workers
            .into_iter()
            .map(|worker| match worker {
                Ok(handle) => handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
                Err(result) => result,
            })
            .chain(std::iter::once(tail))
            .collect()
    })
}

pub struct Catalog<T> {
    entries: IndexMap<String, T>,
    policy: Option<BTreeSet<String>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccessDenied {
    UnknownTool,
    Denied,
}

impl<T> Catalog<T> {
    pub fn new(policy: Option<BTreeSet<String>>) -> Self {
        Self {
            entries: IndexMap::new(),
            policy,
        }
    }

    pub fn policy(&self) -> Option<&BTreeSet<String>> {
        self.policy.as_ref()
    }

    pub fn insert(&mut self, name: String, tool: T) -> bool {
        match self.entries.entry(name) {
            indexmap::map::Entry::Vacant(entry) => {
                entry.insert(tool);
                true
            }
            indexmap::map::Entry::Occupied(_) => false,
        }
    }

    pub fn get(&self, name: &str) -> Option<&T> {
        self.entries.get(name)
    }

    pub fn values(&self) -> impl Iterator<Item = &T> {
        self.entries.values()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn permits(&self, name: &str) -> bool {
        self.policy
            .as_ref()
            .is_none_or(|policy| policy.contains(name))
    }

    pub fn advertised(&self) -> impl Iterator<Item = &T> {
        self.entries
            .iter()
            .filter_map(|(name, tool)| self.permits(name).then_some(tool))
    }

    pub fn authorized<'a>(
        &'a self,
        name: &str,
        allows: impl FnOnce() -> bool,
    ) -> Result<&'a T, AccessDenied> {
        let tool = self.get(name).ok_or(AccessDenied::UnknownTool)?;
        if self.permits(name) && allows() {
            Ok(tool)
        } else {
            Err(AccessDenied::Denied)
        }
    }
}
