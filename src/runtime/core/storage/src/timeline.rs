//! Retried appends that never replay an unknown outcome, and exact-identity
//! reconciliation of a retried event.

use crate::Write;

const MAX_APPEND_ATTEMPTS: usize = 32;

#[derive(Debug, Eq, PartialEq)]
pub struct EventConflict;

impl std::fmt::Display for EventConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("timeline identity was reused for different content or scope")
    }
}

impl std::error::Error for EventConflict {}

/// After a lookup by stable event key, join the original sequence only when
/// the host's immutable facts match. Exclude store-assigned metadata from them.
pub fn reconcile_event<Facts: PartialEq + ?Sized>(
    proposed: &Facts,
    retained: &Facts,
    retained_sequence: u64,
) -> Result<u64, EventConflict> {
    if proposed == retained {
        Ok(retained_sequence)
    } else {
        Err(EventConflict)
    }
}

#[derive(Debug)]
pub enum AppendFailure<E> {
    Conflict(E),
    Unknown(E),
    Rejected(E),
}

fn transaction<D, E>(
    mut commit: impl FnMut() -> Result<D, AppendFailure<E>>,
    mut reconcile: impl FnMut(bool) -> Result<Option<D>, E>,
) -> Result<D, E> {
    for remaining in (0..MAX_APPEND_ATTEMPTS).rev() {
        let (conflict, error) = match commit() {
            Ok(document) => return Ok(document),
            Err(AppendFailure::Rejected(error)) => return Err(error),
            Err(AppendFailure::Conflict(error)) => (true, error),
            Err(AppendFailure::Unknown(error)) => (false, error),
        };
        if let Some(document) = reconcile(conflict)? {
            return Ok(document);
        }
        if !conflict || remaining == 0 {
            return Err(error);
        }
    }
    unreachable!("the final attempt returns its result")
}

/// Append on a backend that allocates the sequence and publishes dependent
/// records inside one transaction. Reconciliation runs outside that transaction
/// and an unknown outcome never replays a write.
pub fn append_transaction<D, E>(
    commit: impl FnMut() -> Result<D, AppendFailure<E>>,
    mut reconcile: impl FnMut() -> Result<Option<D>, E>,
) -> Result<D, E> {
    transaction(commit, |_| reconcile())
}

/// Retry a log append with all its position checks. After a confirmed conflict,
/// existing entries alone cannot prove a read-only check passed. Recheck the
/// positions in the next transaction. After an unknown commit, only reconcile
/// actual entries, since a check leaves no record and must never be replayed.
pub fn append_log_transaction<D, E>(
    writes: &[Write<'_>],
    commit: impl FnMut() -> Result<D, AppendFailure<E>>,
    mut reconcile: impl FnMut() -> Result<Option<D>, E>,
) -> Result<D, E> {
    let checks = writes.iter().any(|write| write.entries.is_empty());
    let has_entries = writes.iter().any(|write| !write.entries.is_empty());
    transaction(commit, |conflict| {
        if !has_entries || (conflict && checks) {
            Ok(None)
        } else {
            reconcile()
        }
    })
}
