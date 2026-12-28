//! The one-shot change policy. The normal declarative compiler owns the
//! topology and phase bindings. Only the decision and evidence rules live here.
use super::{Declarative, Workflow};
use crate::agents::{
    Agent,
    software_factory::{NAME, workers},
};
use runtime::engine::{Definition, Extension, Launch, PhaseCompletion, PhaseInput, Seed};
use serde_json::{Value, json};
use std::sync::Arc;

pub fn definition(primary: &Agent) -> Result<Definition, String> {
    let spec: Workflow =
        serde_json::from_str(include_str!("software_factory.json")).map_err(|e| e.to_string())?;
    spec.build(
        NAME,
        &workers(primary),
        Some(|base| Arc::new(Factory(base))),
    )
}

struct Factory(Declarative);

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{key} must be non-empty text"))
}

fn latest<'a>(p: &'a PhaseInput, phase: &str) -> Result<&'a Value, String> {
    p.history
        .iter()
        .rev()
        .find(|c| c.phase == phase)
        .map(|c| &c.output)
        .ok_or_else(|| format!("missing {phase} result"))
}

impl Extension for Factory {
    fn validate_launch(&self, launch: &mut Launch) -> Result<(), String> {
        field(&launch.input, "goal")?;
        if launch.input.as_object().is_none_or(|o| o.len() != 1) {
            return Err("Include the entire assignment in goal".into());
        }
        self.0.validate_launch(launch)
    }

    fn seed(&self, p: &PhaseInput) -> Result<Option<Seed>, String> {
        let Some(mut seed) = self.0.seed(p)? else {
            return Ok(None);
        };
        seed.text.push_str("\nSupply a non-empty report string with every completion. Follow repository instructions. Preserve unrelated changes. Do not commit, push or publish from a phase.");
        if p.phase != "scope" {
            seed.text
                .push_str(&format!("\nOriginal request: {}", p.launch["goal"]));
            if p.source.as_deref() != Some("scope") {
                seed.text
                    .push_str(&format!("\nScope: {}", latest(p, "scope")?));
            }
        }
        Ok(Some(seed))
    }

    fn validate(&self, p: &PhaseInput, result: &Value) -> Result<PhaseCompletion, String> {
        field(result, "report")?;
        let route = field(result, "route")?;
        match p.phase.as_str() {
            "consent" => {
                let answer = p
                    .operator_answer
                    .as_deref()
                    .ok_or("Ask the operator and wait for their response.")?;
                let approved = answer.trim().eq_ignore_ascii_case("approve migration");
                if (route == "approved") != approved {
                    return Err("The route must match the operator's migration decision.".into());
                }
            }
            "implement" if route == "built" => {
                field(result, "revision")?;
            }
            "tests" | "review" => {
                field(result, "revision")?;
                if !result["passed"].is_boolean() {
                    return Err("Include passed as a boolean and report the evidence.".into());
                }
            }
            _ => {}
        }
        Ok(PhaseCompletion {
            route: Some(route.into()),
            output: result.clone(),
        })
    }

    fn execute(&self, p: &PhaseInput) -> Result<Value, String> {
        let build = latest(p, "implement")?;
        let revision = field(build, "revision")?;
        let mut problems = vec![];
        for (port, check) in &p.inputs {
            if field(check, "revision")? != revision {
                problems.push(format!("{port} inspected a different revision"));
            }
            if check["passed"] != true {
                problems.push(format!("{port} failed"));
            }
        }
        let passed = problems.is_empty();
        let report = if passed {
            format!("Tests and ownership review passed for {revision}.")
        } else {
            format!("Repair and rerun both checks. {}", problems.join(". "))
        };
        Ok(json!({
            "route": if passed { "pass" } else { "repair" },
            "revision": revision, "report": report,
            "implementation": build["report"], "checks": p.inputs
        }))
    }

    fn report(&self, p: &PhaseInput, completion: &PhaseCompletion) -> Result<Value, String> {
        self.0.report(p, completion)
    }
}
