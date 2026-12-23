use serde_json::json;
use syzygy_runtime_evals::{Outcome, Target, compare, evaluate, plan};

struct Counter {
    count: u32,
    limit: u32,
    closed: bool,
}

impl Target for Counter {
    type Fault = &'static str;
    fn start(&mut self) -> Result<(), Self::Fault> {
        Ok(())
    }
    fn finished(&self) -> Result<bool, Self::Fault> {
        Ok(self.count == 2)
    }
    fn step(&mut self) -> Result<bool, Self::Fault> {
        if self.count == self.limit {
            return Ok(false);
        }
        self.count += 1;
        Ok(true)
    }
    fn close(&mut self) -> Result<(), Self::Fault> {
        self.closed = true;
        Ok(())
    }
}

#[test]
fn closes_after_completion_exhaustion_or_grader_fault() {
    for limit in [1, 2, 3] {
        let mut target = Counter {
            count: 0,
            limit,
            closed: false,
        };
        let outcome = evaluate(&mut target, |t, done| {
            assert!(!t.closed);
            if limit == 3 {
                Err("grader fault")
            } else {
                Ok(done)
            }
        });
        assert_eq!(
            outcome,
            match limit {
                1 => Ok(false),
                2 => Ok(true),
                _ => Err("grader fault"),
            }
        );
        assert!(target.closed);
    }
}

#[test]
fn paired_plans_cover_every_seed_and_fail_on_collisions() {
    let cases = ["one".into(), "two".into()];
    let variants = ["current".into(), "modified".into()];
    let rows = plan(&cases, &variants, 5, 2).unwrap();
    assert_eq!(rows.len(), 8);
    for pair in rows.as_chunks::<2>().0 {
        assert_eq!(pair[0].seed, pair[1].seed);
        assert_eq!(pair[0].case, pair[1].case);
        assert_eq!(pair[0].seed, 5);
    }
    assert!(plan(&cases, &variants, u64::MAX, 2).is_ok());
    assert!(plan(&cases, &["x".into(), "x".into()], 0, 1).is_err());
}

fn result(name: &str, status: &str, used: bool, passed: bool) -> Outcome {
    serde_json::from_value(json!({
        "study":"s","candidate_id":name,"case":"verify", "seed":7, "variant": name, "status":status,
        "passed":passed,"variant_exercised":used, "mode":"checkpoint",
        "checkpoint":"saved", "metrics":{"requests":if passed {2} else {4}}
    }))
    .unwrap()
}

#[test]
fn report_distinguishes_unusable_results_from_a_regression() {
    let mut rows = vec![
        result("base", "completed", true, true),
        result("change", "completed", true, false),
        result("absent", "completed", false, false),
        result("timeout", "incomplete", true, false),
    ];
    let spec = syzygy_runtime_evals::Plan {
        study: "s".into(),
        baseline: "base".into(),
        checkpoint: Some("saved".into()),
        held_out: Default::default(),
        incidents: [("verify".into(), "incident".into())].into(),
        candidates: rows
            .iter()
            .map(|r| (r.variant.clone(), r.candidate_id.clone()))
            .collect(),
        trials: plan(
            &["verify".into()],
            &rows.iter().map(|r| r.variant.clone()).collect::<Vec<_>>(),
            7,
            1,
        )
        .unwrap(),
    };
    assert!(compare(&rows[..3], &spec).is_err());
    rows[0].study = "other".into();
    assert!(compare(&rows, &spec).is_err());
    rows[0].study = "s".into();
    let pairs = compare(&rows, &spec).unwrap().paired;
    assert_eq!(pairs[0].outcome, "regressed");
    assert_eq!(pairs[0].metric_deltas["requests"], 2.0);
    assert_eq!(pairs[1].outcome, "unexercised");
    assert_eq!(pairs[2].outcome, "incomplete");
    assert!(pairs[2].pass_delta.is_none());
    rows[1].checkpoint = Some("different".into());
    assert!(compare(&rows, &spec).is_err());
    rows[1].checkpoint = Some("saved".into());
    rows.push(result("change", "completed", true, false));
    assert!(compare(&rows, &spec).is_err());
}

#[test]
fn admission_serializes_claims_and_preserves_uncertain_attempts() {
    use syzygy_runtime_evals::{Plan, Study, publish};
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let study = Study::open(&root, "s").unwrap();
    let spec = Plan {
        study: "s".into(),
        baseline: "base".into(),
        checkpoint: Some("saved".into()),
        incidents: [("verify".into(), "incident".into())].into(),
        candidates: [("base".into(), "base".into())].into(),
        trials: plan(&["verify".into()], &["base".into()], 7, 1).unwrap(),
        held_out: Default::default(),
    };
    let admission = study.admit(spec).unwrap();
    assert_eq!(
        study.load(admission.id()).unwrap().trials,
        admission.trials()
    );
    assert!(Study::open(&root, "other").is_err());
    let lease = admission.claim(0, None).unwrap();
    assert!(admission.claim(0, Some("concurrent")).is_err());
    publish(&lease.path.join("result.json"), br#"{"status":"error"}"#).unwrap();
    let original = lease.path.clone();
    drop(lease);
    assert!(admission.claim(0, None).is_err());
    let retry = admission
        .claim(0, Some("verified no side effects"))
        .unwrap();
    assert_ne!(retry.path, original);
    assert!(original.join("result.json").exists());
    let result = json!({"study":"s","candidate_id":"base","case":"verify","seed":7,"replica":0,"variant":"base","status":"completed",
        "passed":true,"variant_exercised":true,"mode":"checkpoint","checkpoint":"saved"});
    publish(
        &retry.path.join("result.json"),
        &serde_json::to_vec(&result).unwrap(),
    )
    .unwrap();
    drop(retry);
    assert!(admission.claim(0, None).unwrap().reused);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn exhausted_prefix_refuses_further_charges() {
    let mut budget = syzygy_runtime_evals::Budget::new(
        60.,
        [("steps".into(), 2)].into(),
        [("steps".into(), 1)].into(),
    )
    .unwrap();
    budget.charge("steps").unwrap();
    assert_eq!(budget.charge("steps"), Err("steps".into()));
    assert_eq!(budget.counts()["steps"], 2);
}
