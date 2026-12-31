//! A single lifecycle for hosted and native trials, including partial evidence.
use super::{Target, drive};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrialStatus {
    Completed,
    Incomplete,
    NotApplicable,
    Error,
}
impl TrialStatus {
    pub fn name(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Incomplete => "incomplete",
            Self::NotApplicable => "not_applicable",
            Self::Error => "error",
        }
    }
}
/// One verdict for native and hosted evaluations. Inapplicable and incomplete
/// trials cannot pass, even when all available checks succeeded.
pub fn trial_passed(status: &str, checks: impl IntoIterator<Item = bool>, exercised: bool) -> bool {
    status == TrialStatus::Completed.name() && exercised && checks.into_iter().all(|ok| ok)
}

#[test]
fn verdict_requires_execution_coverage_and_every_check() {
    assert!(trial_passed("completed", [true, true], true));
    assert!(!trial_passed("completed", [false, true], true));
    assert!(!trial_passed("completed", [true], false));
    for status in ["error", "not_applicable", "incomplete"] {
        assert!(!trial_passed(status, [], true));
    }
}

pub struct TrialResult<E> {
    pub status: TrialStatus,
    pub faults: Vec<(&'static str, E)>,
}

/// Cleanup follows every successful admission, including budget exhaustion.
/// Recover evidence once when execution fails before the normal snapshot.
pub fn run_trial<T: Target>(
    applicable: bool,
    arrange: impl FnOnce() -> Result<T, T::Fault>,
    check: impl Fn() -> Result<(), T::Fault>,
    exhausted: impl Fn() -> bool,
    mut snapshot: impl FnMut(&T) -> Result<(), T::Fault>,
    score: impl FnOnce(&T, bool) -> Result<(), T::Fault>,
) -> TrialResult<T::Fault> {
    let mut report = TrialResult {
        status: TrialStatus::NotApplicable,
        faults: Vec::new(),
    };
    if !applicable {
        return report;
    }
    let mut target = None;
    let mut captured = false;
    let result = (|| {
        check()?;
        let t = target.insert(arrange()?);
        let done = drive(t)?;
        check()?;
        snapshot(t)?;
        captured = true;
        score(t, done)?;
        check()?;
        Ok(done)
    })();
    report.status = match result {
        Ok(true) => TrialStatus::Completed,
        Ok(false) => TrialStatus::Incomplete,
        Err(err) => {
            report.faults.push(("", err));
            if exhausted() {
                TrialStatus::Incomplete
            } else {
                TrialStatus::Error
            }
        }
    };
    if let Some(mut target) = target {
        if !captured && let Err(err) = snapshot(&target) {
            report.faults.push(("snapshot", err));
            report.status = TrialStatus::Error;
        }
        if let Err(err) = target.close() {
            report.faults.push(("cleanup", err));
            report.status = TrialStatus::Error;
        }
    }
    report
}

impl<T: Target> Target for &mut T {
    type Fault = T::Fault;
    fn start(&mut self) -> Result<(), Self::Fault> {
        (**self).start()
    }
    fn finished(&self) -> Result<bool, Self::Fault> {
        (**self).finished()
    }
    fn step(&mut self) -> Result<bool, Self::Fault> {
        (**self).step()
    }
    fn close(&mut self) -> Result<(), Self::Fault> {
        (**self).close()
    }
}

pub fn evaluate<T: Target, R>(
    target: &mut T,
    score: impl FnOnce(&T, bool) -> Result<R, T::Fault>,
) -> Result<R, T::Fault> {
    let mut value = None;
    let report = run_trial(
        true,
        || Ok(target),
        || Ok(()),
        || false,
        |_| Ok(()),
        |t, done| {
            value = Some(score(t, done)?);
            Ok(())
        },
    );
    match report.faults.into_iter().next() {
        Some((_, err)) => Err(err),
        None => Ok(value.expect("successful trial was scored")),
    }
}
