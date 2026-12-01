//! Local dispatch ordering for durable work references.
//!
//! This queue may be rebuilt from durable notifications and snapshots. The
//! worker's ownership port remains authoritative for claims and state changes.

use std::{collections::HashSet, hash::Hash};

use indexmap::IndexMap;

/// An expired running attempt can retain interruption evidence but cannot run again.
pub fn attempt_action(state: &str) -> AttemptAction {
    match state {
        "pending" => AttemptAction::Run,
        "running" => AttemptAction::Interrupt,
        _ => AttemptAction::LeaveRetained,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttemptAction {
    Run,
    Interrupt,
    LeaveRetained,
}

pub struct Candidate<K, R, T> {
    /// Stable host key shared by every notification and retry for this item.
    pub key: K,
    /// Items with the same host resource key take turns in this queue.
    pub resource: R,
    pub created_at: String,
    /// Ascending host order for items with the same creation time.
    pub tie_breaker: String,
    pub payload: T,
}

struct Queued<K, R, T> {
    candidate: Candidate<K, R, T>,
    retry_at: f64,
}

pub struct ReadyQueue<K, R, T> {
    pending: IndexMap<K, Queued<K, R, T>>,
}

impl<K, R, T> Default for ReadyQueue<K, R, T> {
    fn default() -> Self {
        Self {
            pending: IndexMap::new(),
        }
    }
}

impl<K: Eq + Hash + Clone, R: Eq + Hash + Clone, T> ReadyQueue<K, R, T> {
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Update a notification without resetting an existing contention delay.
    pub fn observe(&mut self, candidate: Candidate<K, R, T>) {
        if let Some(queued) = self.pending.get_mut(&candidate.key) {
            queued.candidate = candidate;
        } else {
            self.pending.insert(
                candidate.key.clone(),
                Queued {
                    candidate,
                    retry_at: 0.0,
                },
            );
        }
    }

    pub fn retry(&mut self, candidate: Candidate<K, R, T>, retry_at: f64) {
        self.pending.insert(
            candidate.key.clone(),
            Queued {
                candidate,
                retry_at,
            },
        );
    }

    /// Reserve available local slots in creation order, one per resource.
    pub fn take_ready(&mut self, now: f64, mut active: HashSet<R>, capacity: usize) -> Vec<(R, T)> {
        if active.len() >= capacity {
            return Vec::new();
        }
        let mut eligible: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, item)| now >= item.retry_at)
            .collect();
        eligible.sort_by_key(|(_, item)| (&item.candidate.created_at, &item.candidate.tie_breaker));
        let mut ready = Vec::new();
        for (identity, item) in eligible {
            let resource = item.candidate.resource.clone();
            if active.insert(resource.clone()) {
                ready.push((identity.clone(), resource));
                if active.len() == capacity {
                    break;
                }
            }
        }
        ready
            .into_iter()
            .filter_map(|(identity, resource)| {
                self.pending
                    .shift_remove(&identity)
                    .map(|item| (resource, item.candidate.payload))
            })
            .collect()
    }
}
