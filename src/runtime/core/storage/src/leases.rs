//! Bounded waiting for a busy mutation guard.

use std::time::{Duration, Instant};

/// Retry a busy mutation guard for a bounded interval. No attempt runs unless
/// the store returns a claim, and faults from an enclosing claim stop the wait.
pub fn acquire_mutation<T, E>(
    mut acquire: impl FnMut() -> Result<Option<T>, E>,
    mut wait: impl FnMut(Duration),
) -> Result<Option<T>, E> {
    let started = Instant::now();
    loop {
        if let Some(claim) = acquire()? {
            return Ok(Some(claim));
        }
        if started.elapsed() >= Duration::from_secs(30) {
            return Ok(None);
        }
        wait(Duration::from_millis(25));
    }
}
