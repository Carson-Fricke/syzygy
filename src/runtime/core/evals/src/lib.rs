//! Bounded, paired trials over ordinary engine targets and host callbacks.
//! The caller owns credentials, fixture installation and the grading oracle.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use syzygy_runtime_engine::{Engine, Error, Window, read::Event};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Trial {
    pub case: String,
    pub variant: String,
    pub seed: u64,
    pub replica: u32,
}

/// Stable, offline matrix order, independent of worker completion order.
pub fn plan(
    cases: &[String],
    variants: &[String],
    seed: u64,
    repeat: u32,
) -> Result<Vec<Trial>, String> {
    for values in [cases, variants] {
        let mut ids = BTreeSet::new();
        if values.is_empty() || values.iter().any(|v| v.trim().is_empty() || !ids.insert(v)) {
            return Err("expected distinct, nonempty cases and variants".into());
        }
    }
    if repeat == 0 {
        return Err("at least one repeat is required".into());
    }
    let mut trials = vec![];
    for replica in 0..repeat {
        let seed = seed.checked_add(replica as u64).ok_or("seed overflow")?;
        for case in cases {
            for variant in variants {
                trials.push(Trial {
                    case: case.clone(),
                    variant: variant.clone(),
                    seed,
                    replica,
                });
            }
        }
    }
    Ok(trials)
}

/// One invocation of step must either charge a unit and advance, or signal
/// that there is no more work. Incomplete is a normal, reportable outcome.
pub trait Target {
    type Fault;
    fn start(&mut self) -> Result<(), Self::Fault>;
    fn finished(&self) -> Result<bool, Self::Fault>;
    fn step(&mut self) -> Result<bool, Self::Fault>;
    fn close(&mut self) -> Result<(), Self::Fault>;
}

pub fn drive<T: Target>(target: &mut T) -> Result<bool, T::Fault> {
    target.start()?;
    while !target.finished()? {
        if !target.step()? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Run one target through scoring and always release its resources.
/// Python hosts use drive with their own finally block to retain partial evidence.
pub fn evaluate<T: Target, R>(
    target: &mut T,
    score: impl FnOnce(&T, bool) -> Result<R, T::Fault>,
) -> Result<R, T::Fault> {
    let result = drive(target).and_then(|finished| score(target, finished));
    let closed = target.close();
    result.and_then(|value| closed.map(|()| value))
}

/// Per-trial committed facts only. The evidence writer advances its own cursor
/// after publishing each event. Independent forks never contribute usage.
pub fn observe(
    engine: &Engine,
    root: &str,
    cursors: &BTreeMap<String, u64>,
) -> Result<Vec<Event>, Error> {
    let mut changes = vec![];
    for id in engine.execution_tree(root)? {
        let after = cursors.get(&id).copied();
        changes.extend(engine.events(
            &id,
            Window {
                after,
                ..Window::default()
            },
        )?);
    }
    Ok(changes)
}

#[derive(Debug, Deserialize)]
pub struct Outcome {
    pub case: String,
    pub variant: String,
    pub seed: u64,
    #[serde(default)]
    pub replica: u32,
    #[serde(default)]
    pub checkpoint: Option<String>,
    #[serde(default)]
    pub mode: String,
    pub status: String,
    pub passed: bool,
    #[serde(default)]
    pub variant_exercised: bool,
    #[serde(default)]
    pub metrics: BTreeMap<String, f64>,
}

#[derive(Debug, Serialize)]
pub struct Comparison {
    pub case: String,
    pub seed: u64,
    pub replica: u32,
    pub mode: String,
    pub checkpoint: Option<String>,
    pub baseline: String,
    pub candidate: String,
    pub both_completed: bool,
    pub both_exercised: bool,
    pub pass_delta: Option<i8>,
    pub metric_deltas: BTreeMap<String, f64>,
    pub outcome: &'static str,
}

impl Outcome {
    fn key(&self) -> (&str, u64, u32, &str, Option<&str>) {
        (
            &self.case,
            self.seed,
            self.replica,
            &self.mode,
            self.checkpoint.as_deref(),
        )
    }
}

pub fn compare(rows: &[Outcome], baseline: &str) -> Result<Vec<Comparison>, String> {
    let mut seen = BTreeSet::new();
    let mut reference = BTreeMap::new();
    for row in rows {
        if !seen.insert((row.key(), &row.variant)) {
            return Err("duplicate trial outcome".into());
        }
        if row.variant == baseline {
            reference.insert(row.key(), row);
        }
    }
    if reference.is_empty() {
        return Err("baseline has no outcomes".into());
    }
    let mut pairs = vec![];
    for b in rows.iter().filter(|r| r.variant != baseline) {
        let a = reference
            .get(&b.key())
            .ok_or("no matching baseline for trial")?;
        let both_completed = a.status == "completed" && b.status == "completed";
        let both_exercised = a.variant_exercised && b.variant_exercised;
        let pass_delta =
            (both_completed && both_exercised).then(|| i8::from(b.passed) - i8::from(a.passed));
        let mut metric_deltas = BTreeMap::new();
        if pass_delta.is_some() {
            for (name, candidate) in &b.metrics {
                if let Some(current) = a.metrics.get(name) {
                    let delta = candidate - current;
                    if !delta.is_finite() {
                        return Err("invalid metric delta".into());
                    }
                    metric_deltas.insert(name.clone(), delta);
                }
            }
        }
        let outcome = match pass_delta {
            Some(1) => "recovered",
            Some(-1) => "regressed",
            Some(_) if b.passed => "both_passed",
            Some(_) => "both_failed",
            None if a.status == "not_applicable" || b.status == "not_applicable" => {
                "not_applicable"
            }
            None if !both_completed => "incomplete",
            None => "unexercised",
        };
        pairs.push(Comparison {
            case: b.case.clone(),
            seed: b.seed,
            replica: b.replica,
            mode: b.mode.clone(),
            checkpoint: b.checkpoint.clone(),
            baseline: baseline.to_owned(),
            candidate: b.variant.clone(),
            both_completed,
            both_exercised,
            pass_delta,
            metric_deltas,
            outcome,
        });
    }
    Ok(pairs)
}
