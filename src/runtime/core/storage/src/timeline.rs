//! Retried appends that never replay an unknown outcome, and exact-identity
//! reconciliation of a retried event.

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

/// A reconciliation read may return an accepted document or, after a confirmed
/// conflict, allow another transaction. Unknown outcomes never replay a write.
fn after_failure<D, E>(
    failure: AppendFailure<E>,
    can_retry: bool,
    reconcile: impl FnOnce() -> Result<Option<D>, E>,
) -> Result<Option<D>, E> {
    let (conflict, error) = match failure {
        AppendFailure::Rejected(error) => return Err(error),
        AppendFailure::Conflict(error) => (true, error),
        AppendFailure::Unknown(error) => (false, error),
    };
    match reconcile()? {
        Some(document) => Ok(Some(document)),
        None if conflict && can_retry => Ok(None),
        None => Err(error),
    }
}

fn retry_append<D, E>(mut attempt: impl FnMut(bool) -> Result<Option<D>, E>) -> Result<D, E> {
    for remaining in (0..MAX_APPEND_ATTEMPTS).rev() {
        if let Some(document) = attempt(remaining > 0)? {
            return Ok(document);
        }
    }
    unreachable!("an exhausted conflict is returned by after_failure")
}

/// Append on a backend that allocates the sequence and publishes dependent
/// records inside one transaction. Reconciliation runs outside that transaction.
pub fn append_transaction<D, E>(
    mut commit: impl FnMut() -> Result<D, AppendFailure<E>>,
    mut reconcile: impl FnMut() -> Result<Option<D>, E>,
) -> Result<D, E> {
    retry_append(|can_retry| match commit() {
        Ok(document) => Ok(Some(document)),
        Err(failure) => after_failure(failure, can_retry, &mut reconcile),
    })
}
