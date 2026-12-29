//! The one-shot change policy. The normal declarative compiler owns the
//! topology and phase bindings. Only the decision and evidence rules live here.
use super::{Declarative, Workflow};
use crate::agents::{
    Agent,
    software_factory::{NAME, workers},
};
use crate::skills::DIMENSIONS;
use runtime::{
    engine::{
        Conversation, Definition, Engine, Extension, Launch, PhaseCompletion, PhaseInput, Seed,
    },
    workspace::{Workspace, project},
};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};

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

fn ownership(scope: &Value) -> Result<&serde_json::Map<String, Value>, String> {
    let owners = scope["ownership"].as_object().filter(|map| !map.is_empty())
        .ok_or("Include ownership as a nonempty object mapping behaviors to their canonical owner paths.")?;
    for key in owners.keys() {
        if key.trim().is_empty() {
            return Err("Every ownership key must name a behavior.".into());
        }
        field(&scope["ownership"], key).map_err(|e| format!("ownership.{e}"))?;
    }
    Ok(owners)
}

fn conformance(scope: &Value, review: &Value) -> Result<bool, String> {
    let verdict = &review["conformance"];
    let passed = verdict["passed"]
        .as_bool()
        .ok_or("Include conformance.passed as a boolean.")?;
    for behavior in ownership(scope)?.keys() {
        field(&verdict["evidence"], behavior).map_err(|e| format!("conformance.evidence.{e}"))?;
    }
    Ok(passed)
}

fn ontology(path: &Path) -> Result<Option<String>, String> {
    Workspace::new(path)
        .and_then(|ws| project::ontology(&ws))
        .map(|doc| doc.map(|(_, text)| text))
        .map_err(|err| format!("Cannot verify ONTOLOGY.md in {} ({err})", path.display()))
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

    fn capture_launch(
        &self,
        engine: &Engine,
        caller: &Conversation,
        data: &mut Value,
    ) -> Result<(), String> {
        let config = engine
            .current_configuration(&caller.id)
            .map_err(|e| e.to_string())?
            .ok_or("The factory requires a configured workspace.")?;
        let workspace = &config.facts.workspace;
        *data = json!({"workspace":workspace,"ontology":ontology(workspace)?});
        Ok(())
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
        if p.phase == "implement" && latest(p, "scope")?.get("ownership").is_none() {
            seed.text.push_str("\nThis run predates structured planning. Before editing, reconstruct ownership from the original scope. Include ownership in the build result as a nonempty object mapping each behavior to its canonical owner path.");
        }
        Ok(Some(seed))
    }

    fn validate(&self, p: &PhaseInput, result: &Value) -> Result<PhaseCompletion, String> {
        field(result, "report")?;
        let route = field(result, "route")?;
        let mut output = result.clone();
        match p.phase.as_str() {
            "scope" if route != "blocked" => {
                ownership(result)?;
            }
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
                if latest(p, "scope")?.get("ownership").is_none() {
                    ownership(result)?;
                }
                // Only immutable launch data can supply the original. Do not
                // repeat the document in each phase when it hasn't changed.
                output["ontology"] = if let Some(original) = p.launch_data.get("ontology") {
                    let current = ontology(Path::new(field(&p.launch_data, "workspace")?))?;
                    if current.as_deref() != original.as_str() {
                        json!({"changed":true,"before":original,"present":current.is_some()})
                    } else {
                        json!({"changed":false,"present":current.is_some()})
                    }
                } else {
                    json!({"baseline":"Earlier run. Verify original ownership independently and fail if evidence is insufficient."})
                };
            }
            "tests" | "review" | "cross_review" => {
                field(result, "revision")?;
                if !result["passed"].is_boolean() {
                    return Err("Include passed as a boolean and report the evidence.".into());
                }
                if p.phase != "tests" {
                    let scope = latest(p, "scope")?;
                    let plan = if scope.get("ownership").is_some() {
                        scope
                    } else {
                        latest(p, "implement")?
                    };
                    let conforms = conformance(plan, result)?;
                    if !conforms {
                        output["passed"] = json!(false);
                    }
                    // A reviewer can report insufficient evidence, but can never
                    // pass with a missing dimension or a self-reported average.
                    output["score"] = match score(&result["architecture"]) {
                        Ok(mean) => json!(mean),
                        Err(_) if output["passed"] == false => Value::Null,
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
            if port != "tests" && check["conformance"]["passed"] != true {
                problems.push(format!("{port} failed architectural conformance"));
            } else if check["passed"] != true {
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
            format!("Tests, ownership and both architecture reviews passed for {revision}.")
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
                "**Architecture {mean:.1}/10** (equal-weight mean) · Ownership {}\n\n{}",
                if output["conformance"]["passed"] == true {
                    "passed"
                } else {
                    "failed"
                },
                field(output, "report")?
            );
            if let Some(evidence) = output["conformance"]["evidence"].as_object() {
                for (behavior, reason) in evidence {
                    report.push_str(&format!(
                        "\n\n- **{behavior}** — {}",
                        reason.as_str().unwrap_or_default()
                    ));
                }
            }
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
    fn conformance_needs_a_real_verdict_and_evidence_for_every_owner() {
        for bad in [
            json!({}),
            json!({"ownership":{}}),
            json!({"ownership":{"":"src"}}),
            json!({"ownership":{"render":" "}}),
        ] {
            assert!(ownership(&bad).is_err());
        }
        let scope = json!({"ownership":{"read":"files","render":"viewer"}});
        let mut review = json!({"passed": true, "conformance":{"evidence":{"read":"files.rs"}}});
        assert!(conformance(&scope, &review).is_err());
        review["conformance"]["passed"] = json!(true);
        assert!(conformance(&scope, &review).is_err());
        review["conformance"]["evidence"]["render"] = json!("  ");
        assert!(conformance(&scope, &review).is_err());
        review["conformance"]["evidence"]["render"] = json!("viewer.rs");
        assert_eq!(conformance(&scope, &review), Ok(true));
        review["conformance"]["passed"] = json!(false);
        assert_eq!(conformance(&scope, &review), Ok(false));
    }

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
        let mut launch = Launch::new(NAME, json!({"goal":"Fix the UI"}));
        assert_eq!(
            d.extension.validate_launch(&mut launch).unwrap_err(),
            "Missing reviewer"
        );
    }
}
