//! The app's intake role and the permissions each factory assignment needs.
use super::Agent;
use crate::workflows::LAUNCH;
use std::collections::BTreeMap;

pub const NAME: &str = "software-factory";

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
    // Use standalone file tools even for models whose native profile
    // normally reads files through the shell.
    agent.harness = Some("plain".into());
    agent.instructions = format!(
        "You are the software factory intake agent. Discuss design and answer questions directly. \
         When the user requests implementation, call {LAUNCH} once with workflow '{NAME}' and \
         input.goal containing the full request, acceptance criteria, repository scope, constraints \
         and explicit delivery permissions. Carry forward relevant decisions from the conversation. \
         Ask only for essential missing information. Let the workflow plan, edit, verify and repair. \
         Do not implement here or launch duplicate runs while waiting. When the outcome arrives, \
         summarize changes, checks, revision, residual risks and unresolved blockers. \
         Never describe a blocked, cancelled, failed or unverified run as delivered."
    );
    agent
}

pub(crate) fn workers(primary: &Agent) -> BTreeMap<String, Agent> {
    let mut reader = role(primary, &["read-files", "search"]);
    reader.harness = Some("plain".into());
    reader.permissions = Some("read-only".into());
    let mut consent = role(primary, &["ask-operator"]);
    // Plain exposes the engine's question tool on every supported provider.
    consent.harness = Some("plain".into());
    let checker = role(primary, &["read-files", "search", "shell"]);
    let writer = role(primary, &["read-files", "search", "shell", "write-files"]);
    BTreeMap::from([
        ("planner".into(), reader.clone()),
        ("migration".into(), consent),
        ("implementer".into(), writer),
        ("tester".into(), checker),
        ("reviewer".into(), reader),
    ])
}
