//! Declarative workflow registrations. Execution, routing and delivery
//! belong to the engine, including for definitions compiled into the app.
pub mod software_factory;
use crate::agents::Agent;
use runtime::engine::{
    AgentPhase, Definition, Extension, FeedRule, LaunchTool, Operation, Outcome, Phase,
    PhaseCompleteTool, PhaseCompletion, PhaseDisplay, PhaseInput, Seed, configuration::*,
};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};

pub const LAUNCH: &str = "launch_workflow";
pub const MESSAGE: &str = "message_agent";
pub const COMPLETE: &str = "complete_phase";
pub type Catalog = BTreeMap<String, Arc<Definition>>;

/// Commands addressed to a registered workflow by the operator.
pub fn command(text: &str) -> Option<runtime::engine::Launch> {
    software_factory::command(text)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workflow {
    pub version: String,
    pub title: Option<String>,
    pub initial: String,
    #[serde(default)]
    pub phases: Vec<Stage>,
    #[serde(default)]
    pub feeds: Vec<FeedRule>,
    pub input: Option<Value>,
    #[serde(default)]
    pub budget: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stage {
    name: String,
    agent: Option<String>,
    assignment: Option<String>,
    outcome: Option<Outcome>,
    #[serde(default)]
    reuse: bool,
    #[serde(default)]
    participants: BTreeMap<String, Helper>,
    #[serde(default)]
    inputs: Vec<String>,
    #[serde(default)]
    required: Vec<String>,
    #[serde(default)]
    routes: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    display: PhaseDisplay,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Helper {
    agent: String,
    assignment: String,
    #[serde(default)]
    message_targets: Vec<String>,
}
struct Participant {
    config: AgentConfig,
    assignment: String,
    targets: Vec<String>,
}
/// Phase prompts receive the actual port values and declared choices.
/// A deterministic join forwards its inputs. Domain logic belongs in an Extension.
struct Declarative {
    prompts: BTreeMap<String, (String, Vec<String>)>,
    helpers: BTreeMap<String, BTreeMap<String, Participant>>,
    budget: u64,
}
impl Extension for Declarative {
    fn validate_launch(&self, launch: &mut runtime::engine::Launch) -> Result<(), String> {
        if launch.budget == 0 {
            launch.budget = self.budget;
        }
        Ok(())
    }
    fn participants(&self, p: &PhaseInput) -> Result<Vec<runtime::engine::Spawn>, String> {
        use runtime::engine::{Agent, Delivery, Spawn};
        let Some(helpers) = self.helpers.get(&p.phase) else {
            return Ok(vec![]);
        };
        let root = p.agent.as_deref().ok_or("missing phase owner")?;
        let id = |name: &str| format!("{}:{}:{name}", p.run, p.attempt_id);
        helpers
            .iter()
            .map(|(name, h)| {
                let mut spec = Agent::bind(h.config.clone());
                spec.message_targets = h
                    .targets
                    .iter()
                    .map(|to| {
                        if to == "$root" {
                            root.to_owned()
                        } else {
                            id(to)
                        }
                    })
                    .collect();
                let assignment = Delivery::assignment(&format!(
                    "{}\nInputs: {}",
                    h.assignment,
                    serde_json::json!(p.inputs)
                ))
                .map_err(|e| e.to_string())?;
                Ok(Spawn {
                    id: Some(id(name)),
                    spec,
                    assignment,
                })
            })
            .collect()
    }
    fn seed(&self, p: &PhaseInput) -> Result<Option<Seed>, String> {
        let Some((assignment, routes)) = self.prompts.get(&p.phase) else {
            return Ok(None);
        };
        Ok(Some(Seed::new(format!(
            "{assignment}\nInputs: {}\nCall {COMPLETE} with a completion object including route (one of {}) and your result.",
            serde_json::json!(p.inputs),
            routes.join(", ")
        ))))
    }
    fn execute(&self, p: &PhaseInput) -> Result<Value, String> {
        Ok(serde_json::json!(p.inputs))
    }
    fn validate(&self, p: &PhaseInput, result: &Value) -> Result<PhaseCompletion, String> {
        Ok(PhaseCompletion {
            route: self
                .prompts
                .contains_key(&p.phase)
                .then(|| {
                    result
                        .get("route")
                        .and_then(Value::as_str)
                        .map(String::from)
                })
                .flatten(),
            output: result.clone(),
        })
    }
    fn report(&self, _: &PhaseInput, c: &PhaseCompletion) -> Result<Value, String> {
        Ok(c.output.get("report").cloned().unwrap_or_default())
    }
}
impl Workflow {
    pub fn compile(self, id: &str, agents: &BTreeMap<String, Agent>) -> Result<Definition, String> {
        self.build(id, agents, None)
    }

    fn build(
        self,
        id: &str,
        agents: &BTreeMap<String, Agent>,
        custom: Option<&dyn Fn(Declarative) -> Arc<dyn Extension>>,
    ) -> Result<Definition, String> {
        let mut d = Definition::new(id, self.version, self.initial, vec![]);
        if let Some(title) = self.title {
            d.title = title
        }
        if let Some(input) = self.input {
            d.input = input
        }
        d.feeds = self.feeds;
        let mut prompts = BTreeMap::new();
        let mut helpers = BTreeMap::new();
        for s in self.phases {
            let name = s.name;
            if !s.participants.is_empty() {
                if s.agent.is_none() {
                    return Err(format!("participants need an agent phase in {name}"));
                }
                let mut group = BTreeMap::new();
                for (id, helper) in &s.participants {
                    if id == "$root"
                        || id.trim().is_empty()
                        || helper.assignment.trim().is_empty()
                        || helper.message_targets.iter().any(|to| {
                            to == id || (to != "$root" && !s.participants.contains_key(to))
                        })
                    {
                        return Err(format!("invalid participant {id} in {name}"));
                    }
                    let config = agents
                        .get(&helper.agent)
                        .ok_or_else(|| format!("unknown agent {}", helper.agent))?
                        .phase(id, false, !helper.message_targets.is_empty())
                        .map_err(|e| e.to_string())?;
                    group.insert(
                        id.clone(),
                        Participant {
                            config,
                            assignment: helper.assignment.clone(),
                            targets: helper.message_targets.clone(),
                        },
                    );
                }
                helpers.insert(name.clone(), group);
            }
            let mut phase = match (s.agent, s.outcome) {
                (Some(role), None) => {
                    let agent = agents
                        .get(&role)
                        .ok_or_else(|| format!("unknown agent {role}"))?
                        .phase(&role, true, false)
                        .map_err(|e| e.to_string())?;
                    let assignment = s
                        .assignment
                        .filter(|x| !x.trim().is_empty())
                        .ok_or_else(|| format!("missing assignment for {name}"))?;
                    prompts.insert(
                        name.clone(),
                        (assignment.clone(), s.routes.keys().cloned().collect()),
                    );
                    Phase::agent(
                        &name,
                        AgentPhase {
                            agent,
                            assignment,
                            reuse: if s.reuse {
                                ReusePolicy::Continue
                            } else {
                                ReusePolicy::Fresh
                            },
                        },
                    )
                }
                (None, Some(outcome)) => Phase::terminal(&name, outcome),
                (None, None) if s.routes.len() == 1 || custom.is_some() => {
                    Phase::deterministic(&name).replay_safe()
                }
                _ => return Err(format!("invalid phase {name}")),
            };
            if !s.inputs.is_empty() {
                phase.inputs = s.inputs
            }
            phase.required = s.required;
            if !s.routes.is_empty() {
                d.routes.insert(name.clone(), s.routes);
            }
            d.display.insert(name, s.display);
            d.phases.push(phase)
        }
        for rule in &d.feeds {
            if rule.projection != "tool_activity" {
                return Err(format!("unknown projection {}", rule.projection));
            }
            for end in [&rule.publisher, &rule.subscriber] {
                if let Some(role) = &end.participant
                    && !helpers
                        .get(&end.phase)
                        .is_some_and(|g| g.contains_key(role))
                {
                    return Err(format!("unknown participant {role}"));
                }
            }
        }
        let base = Declarative {
            prompts,
            helpers,
            budget: self.budget,
        };
        d.extension = match custom {
            Some(wrap) => wrap(base),
            None => Arc::new(base),
        };
        d.validate().map_err(|e| e.to_string())?;
        Ok(d)
    }
}
pub fn register(registry: &mut Registries, definitions: &Catalog, config: &AgentConfig) {
    let tool = |name: &str, description: &str, schema, handler| RegisteredTool {
        declaration: Declaration::Function {
            name: name.into(),
            description: description.into(),
            schema,
            strict: false,
        },
        operation: Operation::Write,
        handler,
    };
    if config.application_tools().iter().any(|tool| tool == LAUNCH) {
        let defs = definitions.values().map(Arc::as_ref).collect::<Vec<_>>();
        registry.tools.insert(
            LAUNCH.into(),
            tool(
                LAUNCH,
                "Start a registered workflow. Its result returns to this conversation.",
                LaunchTool::parameters(&defs),
                Arc::new(LaunchTool),
            ),
        );
    }
    registry.phase_completion = Some(tool(
        COMPLETE,
        "Submit this workflow phase's result and selected route.",
        PhaseCompleteTool::parameters(Some(&config.spec().contract)),
        Arc::new(PhaseCompleteTool),
    ));
}

pub fn register_messages(registry: &mut Registries, targets: &[String]) {
    use runtime::engine::MessageTool;
    if targets.is_empty() {
        return;
    }
    registry.tools.insert(
        MESSAGE.into(),
        RegisteredTool {
            declaration: Declaration::Function {
                name: MESSAGE.into(),
                description: "Send a message to a participant of this phase.".into(),
                schema: MessageTool::parameters(targets),
                strict: false,
            },
            operation: Operation::Write,
            handler: Arc::new(MessageTool),
        },
    );
}
