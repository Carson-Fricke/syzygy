//! The one-shot change policy. The normal declarative compiler owns the
//! topology and phase bindings. Only the decision and evidence rules live here.
use super::{Declarative, Workflow};
use crate::agents::{
    Agent,
    software_factory::{NAME, workers},
};
use crate::skills::DIMENSIONS;
use runtime::engine::{Definition, Extension, Launch, PhaseCompletion, PhaseInput, Seed};
use serde_json::{Value, json};
use std::sync::Arc;

/// Only explicit, self-contained commands bypass intake. Discussion and
/// follow-ups that need earlier context still go to the intake agent.
pub(super) fn command(text: &str) -> Option<Launch> {
    let text = text.trim();
    let lower = text.to_ascii_lowercase();
    let goal = if let Some(rest) = lower.strip_prefix("/software-factory")
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        rest.trim_start()
    } else {
        let request = lower.strip_prefix("please ").unwrap_or(&lower);
        if request.ends_with('?') {
            return None;
        }
        let target = ["use ", "run ", "launch ", "start "]
            .iter()
            .find_map(|prefix| request.strip_prefix(prefix))?;
        let target = target.strip_prefix("the ").unwrap_or(target);
        let rest = target
            .strip_prefix("software factory workflow")
            .or_else(|| target.strip_prefix("software-factory workflow"))?;
        rest.strip_prefix(" to ")
            .or_else(|| rest.strip_prefix(':'))?
    };
    let goal = text[text.len() - goal.len()..].trim();
    Some(Launch::new(NAME, json!({"goal":goal})))
}

pub fn definition(
    primary: &Agent,
    other: &Agent,
    ready: Result<(), String>,
) -> Result<Definition, String> {
    let family = |a: &Agent| syzygy_harness::catalog::family(&a.model).0;
    if family(primary) == family(other) {
        return Err("The two architecture reviewers must use different model families.".into());
    }
    let spec: Workflow =
        serde_json::from_str(include_str!("software_factory.json")).map_err(|e| e.to_string())?;
    spec.build(
        NAME,
        &workers(primary, other),
        Some(&|base| {
            Arc::new(Factory {
                base,
                ready: ready.clone(),
            })
        }),
    )
}

struct Factory {
    base: Declarative,
    ready: Result<(), String>,
}

const MINIMUM: f64 = 9.0;

fn score(architecture: &Value) -> Result<f64, String> {
    let mut total = 0.0;
    for key in DIMENSIONS {
        let entry = &architecture[key];
        let value = entry["score"]
            .as_f64()
            .filter(|n| (0.0..=10.0).contains(n))
            .ok_or_else(|| format!("architecture.{key}.score must be a number from 0 to 10"))?;
        field(entry, "reason").map_err(|e| format!("architecture.{key}.{e}"))?;
        total += value;
    }
    Ok(total / DIMENSIONS.len() as f64)
}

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
        self.ready.clone()?;
        self.base.validate_launch(launch)
    }

    fn seed(&self, p: &PhaseInput) -> Result<Option<Seed>, String> {
        let Some(mut seed) = self.base.seed(p)? else {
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
        let mut output = result.clone();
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
            "tests" | "review" | "cross_review" => {
                field(result, "revision")?;
                if !result["passed"].is_boolean() {
                    return Err("Include passed as a boolean and report the evidence.".into());
                }
                if p.phase != "tests" {
                    // A reviewer can report insufficient evidence, but can never
                    // pass with a missing dimension or a self-reported average.
                    output["score"] = match score(&result["architecture"]) {
                        Ok(mean) => json!(mean),
                        Err(_) if result["passed"] == false => Value::Null,
                        Err(e) => return Err(e),
                    };
                }
            }
            _ => {}
        }
        Ok(PhaseCompletion {
            route: Some(route.into()),
            output,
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
            if port != "tests" {
                match check["score"].as_f64() {
                    Some(n) if n >= MINIMUM => {}
                    Some(n) => problems.push(format!("{port} scored {n}/10, below {MINIMUM}")),
                    None => problems.push(format!("{port} did not score all six dimensions")),
                }
            }
        }
        let passed = problems.is_empty();
        let report = if passed {
            format!("Tests and both architecture reviews passed for {revision}.")
        } else {
            format!(
                "Repair and rerun tests and both reviews. {}",
                problems.join(". ")
            )
        };
        Ok(json!({
            "route": if passed { "pass" } else { "repair" },
            "revision": revision, "report": report,
            "implementation": build["report"], "checks": p.inputs
        }))
    }

    fn report(&self, p: &PhaseInput, completion: &PhaseCompletion) -> Result<Value, String> {
        let output = &completion.output;
        if matches!(p.phase.as_str(), "review" | "cross_review")
            && let Some(mean) = output["score"].as_f64()
        {
            let mut report = format!(
                "**Architecture {mean:.1}/10** (equal-weight mean)\n\n{}",
                field(output, "report")?
            );
            for key in DIMENSIONS {
                let item = &output["architecture"][key];
                report.push_str(&format!(
                    "\n\n- **{} {}/10** — {}",
                    key.replace('_', " "),
                    item["score"],
                    field(item, "reason")?
                ));
            }
            return Ok(report.into());
        }
        self.base.report(p, completion)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reviews_require_every_dimension_and_score_them_equally() {
        let mut card: Value = DIMENSIONS
            .iter()
            .map(|key| {
                (
                    key.to_string(),
                    json!({"score":9, "reason":"Traced the consumer"}),
                )
            })
            .collect();
        card["interface_clarity"]["score"] = 8.into();
        card["dead_code"]["score"] = 10.into();
        assert_eq!(score(&card), Ok(9.0));
        for invalid in [json!(-1), json!(10.1), json!("10"), Value::Null] {
            card["dead_code"]["score"] = invalid;
            assert!(score(&card).is_err());
        }
        card["dead_code"] = json!({"score":10, "reason":" "});
        assert!(score(&card).is_err());
        card.as_object_mut().unwrap().remove("dead_code");
        assert!(score(&card).is_err());
    }

    #[test]
    fn launch_requires_independent_reviewers_and_a_second_account() {
        let primary = Agent::plain("chatgpt", "gpt-6.3-astra");
        let same = Agent::plain("codex", "gpt-6-sol");
        assert!(definition(&primary, &same, Ok(())).is_err());
        let claude = Agent::plain("claude-subscription", "claude-opus-5-6");
        let d = definition(&primary, &claude, Err("Missing reviewer".into())).unwrap();
        let mut launch = command("/software-factory Fix the UI").unwrap();
        assert_eq!(launch.input["goal"], "Fix the UI");
        assert_eq!(
            d.extension.validate_launch(&mut launch).unwrap_err(),
            "Missing reviewer"
        );
    }
}
