//! The app's intake role and the permissions each factory assignment needs.
use super::Agent;
use crate::{
    skills::{ARCHITECTURE, DIMENSIONS},
    workflows::LAUNCH,
};
use runtime::contracts::model::ServedModel;
use std::collections::BTreeMap;
use syzygy_harness::catalog::{claude_family, family};

pub const NAME: &str = "software-factory";

/// Resolve the model once for intake and for every phase using that model.
/// An explicit operator choice wins. Unlisted efforts are never sent.
pub fn defaults(mut agent: Agent, model: Option<ServedModel>) -> Agent {
    agent.harness = Some(agent.profile().to_owned());
    if agent.reasoning_effort.is_none()
        && let Some(model) = model
    {
        agent.reasoning_effort = ["xhigh", "high"]
            .into_iter()
            .find(|level| model.support.reasoning.iter().any(|s| s == level))
            .map(String::from);
    }
    agent
}

pub fn counterpart(primary: &Agent) -> Agent {
    if family(&primary.model).0 == claude_family() {
        Agent::plain("chatgpt", "gpt-6.3-astra")
    } else {
        Agent::plain("claude-subscription", "claude-opus-5-6")
    }
}

/// Use the primary model and its permission ceiling. A factory role has
/// its own tools and instructions, with no recursive delegation.
fn role(primary: &Agent, tools: &[&str]) -> Agent {
    Agent {
        tools: Some(tools.iter().map(|s| s.to_string()).collect()),
        delegation_budget: Some(0),
        delegates: vec![],
        instructions: String::new(),
        replace_prompt: false,
        ..primary.clone()
    }
}

pub fn intake(primary: &Agent) -> Agent {
    let mut agent = role(primary, &["read-files", "search", LAUNCH]);
    agent.instructions = format!(
        "You are the software factory intake agent. Discuss design and answer questions directly. \
         For a request to run the factory or implement a change, your first action is to call \
         {LAUNCH} once with workflow '{NAME}' and \
         input.goal containing the full request, acceptance criteria, repository scope, constraints \
         and explicit delivery permissions. Carry forward relevant decisions from the conversation. \
         Ask only for essential missing information. Let the workflow plan, edit, verify and repair. \
         Never simulate phases yourself. If the tool is missing or fails, report the blocker and stop. \
         Never claim a launch without a real run. Do not relaunch a pending or returned run. \
         When the outcome arrives, \
         summarize changes, checks, both architecture scores, revision, residual risks and unresolved blockers. \
         Never describe a blocked, cancelled, failed or unverified run as delivered."
    );
    agent
}

fn reader(base: &Agent) -> Agent {
    let mut agent = role(base, &["read-files", "search"]);
    agent.permissions = Some("read-only".into());
    agent
}

fn reviewer(base: &Agent) -> Agent {
    let mut agent = reader(base);
    if !agent.skills.iter().any(|s| s == ARCHITECTURE) {
        agent.skills.push(ARCHITECTURE.into());
    }
    agent.instructions = format!(
        "Apply the {ARCHITECTURE} skill to the changed scope and affected callers. Verify every \
         acceptance criterion. Trace dynamic consumers, alternate implementations, retired paths, \
         migrations and missing tests. Never infer correctness from a build or a feed. Do not edit. \
         Return route checked, the revision inspected, boolean passed, and report with findings, \
         file locations, ownership, coverage limits and residual risks. Fail incomplete scope, \
         duplicate behavior or insufficient evidence. Independently verify every planned owner \
         against the actual diff, including unplanned behavior. Compare any ontology change with \
         the supplied baseline and the original request. Return conformance with boolean passed \
         and an evidence object keyed by every exact scope ownership key, each value a nonempty \
         explanation citing the actual owner and implementation paths. Include additional findings \
         in report. Fail conformance for violations or insufficient evidence even with high scores. \
         Include an architecture object with keys {}. \
         Each value must be an object with numeric score from 0 to 10 and a concrete reason. \
         The workflow computes the mean. If evidence is insufficient, fail and explain the gap \
         instead of inventing scores.",
        DIMENSIONS.join(", ")
    );
    agent
}

pub(crate) fn workers(primary: &Agent, other: &Agent) -> BTreeMap<String, Agent> {
    let consent = role(primary, &["ask-operator"]);
    let checker = role(primary, &["read-files", "search", "shell"]);
    let writer = role(primary, &["read-files", "search", "shell", "write-files"]);
    BTreeMap::from([
        ("planner".into(), reader(primary)),
        ("migration".into(), consent),
        ("implementer".into(), writer),
        ("tester".into(), checker),
        ("reviewer".into(), reviewer(primary)),
        ("cross-reviewer".into(), reviewer(other)),
    ])
}
