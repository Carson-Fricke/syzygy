//! Retry and dispatch decisions for one bounded agent session.
//!
//! The session host owns model invocations, trusted dispatch checks, durable
//! output and delivery. This state records repeated failure signatures and
//! chooses whether an already authorized operation should begin.

use std::{collections::HashSet, time::Duration};
use syzygy_runtime_contracts::model::{ErrorKind, ProviderError};

mod context;
mod output;

pub use context::{ContextEntry, group_ranges, retiring_boundary, select_ranked_groups};
pub use output::{Batch, OutputBuffer};

/// Wait cooperatively without holding a stale lease or replaying an operation.
pub fn wait_for_recovery<E>(
    mut remaining: f64,
    mut assert_owned: impl FnMut() -> Result<(), E>,
    mut stop: impl FnMut() -> Result<bool, E>,
    mut pause: impl FnMut(f64) -> Result<(), E>,
) -> Result<(), E> {
    while remaining > 0.0 {
        assert_owned()?;
        if stop()? {
            return Ok(());
        }
        let interval = remaining.min(0.25);
        pause(interval)?;
        remaining -= interval;
    }
    assert_owned()
}

const RECOVERY_DELAYS: [u64; 3] = [1, 2, 4];
const MAX_RECOVERY_DELAY: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Reply,
    Summary,
}

/// The host records this decision. A block needs fresh input, a fault also
/// propagates to the host. Scheduled retries survive the current turn.
pub enum Recovery {
    Retry {
        delay: Duration,
        attempt: usize,
        limit: usize,
    },
    Schedule,
    Block,
    Fault,
}

pub fn continuation_delay(
    base: Duration,
    cap: Duration,
    attempt: u32,
    requested: Option<Duration>,
) -> Duration {
    let requested = requested
        .unwrap_or_default()
        .min(Duration::from_secs(86_400));
    base.saturating_mul(2_u32.pow(attempt.clamp(1, 5) - 1))
        .min(cap)
        .max(requested)
}

const MAX_IDENTICAL_FAILURES: usize = 3;

#[derive(Default)]
pub struct SessionPolicy {
    provider_failures: usize,
    seen_operator_inputs: HashSet<String>,
    last_tool_failures: Vec<(String, String)>,
    repeated_tool_failures: usize,
}

impl SessionPolicy {
    pub fn observe_operator_inputs(&mut self, identities: Vec<String>) {
        if identities.is_empty() {
            return;
        }
        for identity in identities {
            if self.seen_operator_inputs.insert(identity) {
                self.provider_succeeded();
            }
        }
        self.last_tool_failures.clear();
        self.repeated_tool_failures = 0;
    }

    pub fn provider_succeeded(&mut self) {
        self.provider_failures = 0;
    }

    /// Both replies and inline summaries spend the same retry budget.
    /// Transport status is adapter evidence, never a second classification.
    pub fn provider_recovery(
        &mut self,
        error: &ProviderError,
        purpose: Purpose,
        more: bool,
    ) -> Recovery {
        if error.kind == ErrorKind::Fault {
            return Recovery::Fault;
        }
        // An unusable checkpoint cannot be continued as a partial answer.
        if !error.is_transient()
            || (purpose == Purpose::Summary
                && matches!(error.kind, ErrorKind::Empty | ErrorKind::Truncated))
        {
            return Recovery::Block;
        }
        let requested = error.retry_after().unwrap_or_default();
        if more
            && requested <= MAX_RECOVERY_DELAY
            && let Some(&seconds) = RECOVERY_DELAYS.get(self.provider_failures)
        {
            self.provider_failures += 1;
            return Recovery::Retry {
                delay: Duration::from_secs(seconds).max(requested),
                attempt: self.provider_failures,
                limit: RECOVERY_DELAYS.len(),
            };
        }
        Recovery::Schedule
    }

    pub fn observe_tool_failures(&mut self, signature: Vec<(String, String)>) -> bool {
        if signature.is_empty() {
            self.repeated_tool_failures = 0;
        } else if signature == self.last_tool_failures {
            self.repeated_tool_failures += 1;
        } else {
            self.repeated_tool_failures = 1;
        }
        self.last_tool_failures = signature;
        self.repeated_tool_failures >= MAX_IDENTICAL_FAILURES
    }
}
