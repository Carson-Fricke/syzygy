//! A host that registers the engine's control tools, a test workflow
//! extension, and helpers for the sub-agent and workflow tests.

#![allow(dead_code)]

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use serde_json::{Map, Value, json};
use syzygy_runtime_contracts::model::{ModelItem, Provider, RequestOptions};
use syzygy_runtime_engine::{
    Agent, AskTool, Clock, CompleteTool, Conversation, Definition, Delivery, Denial, Engine,
    Extension, Host, HostError, InputKind, LaunchTool, MessageTool, Model, Operation, Outcome,
    Pending, Phase, PhaseCompleteTool, PhaseCompletion, PhaseInput, Seed, Settings, Spawn,
    SpawnTool, Steering, ToolContext, ToolError, ToolOutcome, ToolSet, ToolSpec, TurnOutcome,
    Turned, Window,
};
use syzygy_runtime_storage::{Log, Metadata};

use crate::support::{ManualClock, Script, incoming, lock};

/// The engine's control tools and the test tools every conversation may
/// use, whatever its allowance.
const CONTROL: [&str; 7] = [
    "spawn",
    "ask",
    "complete",
    "phase_complete",
    "message",
    "launch",
    "steer",
];

/// Records what the workflow hooks were asked and answers as the test says.
#[derive(Default)]
pub struct TestExtension {
    /// Deterministic phases run, in order.
    pub executed: Mutex<Vec<String>>,
    /// Make the next `execute` panic, as a crash mid-callback would.
    pub crash: Mutex<bool>,
    /// Make the next `seed` panic.
    pub seed_crash: Mutex<bool>,
    /// Refuse the next seed with this reason.
    pub seed_refusal: Mutex<Option<String>>,
    /// Seeds made, by phase.
    pub seeded: Mutex<Vec<String>>,
    /// The root agent each seed was made for.
    pub seed_agents: Mutex<Vec<Option<String>>>,
    /// Give the draft phase a critic beside its writer.
    pub critic: Mutex<bool>,
    /// Shape the draft phase's assignment and give it source context.
    pub context: Mutex<bool>,
}

impl Extension for TestExtension {
    fn participants(&self, phase: &PhaseInput) -> Result<Vec<Spawn>, String> {
        if phase.phase != "draft" || !*lock(&self.critic) {
            return Ok(Vec::new());
        }
        let writer = format!("{}:draft:{}", phase.run, phase.attempt);
        let mut spec = Agent::new("critic", InputKind::Conversation);
        spec.message_targets = vec![writer.clone()];
        Ok(vec![Spawn {
            id: Some(format!("{writer}:critic")),
            spec,
            assignment: incoming("assignment", "Critique the draft.", "parent"),
        }])
    }

    fn seed(&self, phase: &PhaseInput) -> Result<Option<Seed>, String> {
        if std::mem::take(&mut *lock(&self.seed_crash)) {
            panic!("the worker's process stopped while seeding");
        }
        if let Some(reason) = lock(&self.seed_refusal).take() {
            return Err(reason);
        }
        lock(&self.seeded).push(phase.phase.clone());
        lock(&self.seed_agents).push(phase.agent.clone());
        if phase.phase == "draft" && *lock(&self.context) {
            let mut seed = Seed::new("Draft the note from the source.");
            seed.context = vec![incoming("source-1", "The original request.", "parent").quiet()];
            seed.assignment = Some(
                incoming("brief", "Draft the note from the source.", "parent")
                    .data(json!({"kind": "brief", "attempt": phase.attempt})),
            );
            return Ok(Some(seed));
        }
        if phase.phase != "revise" {
            return Ok(None);
        }
        let verdict = phase
            .inputs
            .get("input")
            .and_then(|input| input.get("verdict"))
            .and_then(Value::as_str)
            .unwrap_or("none")
            .to_owned();
        let mut seed = Seed::new(format!("Revise the draft: {verdict}."));
        seed.data = json!({"verdict": verdict});
        Ok(Some(seed))
    }

    fn execute(&self, phase: &PhaseInput) -> Result<Value, String> {
        lock(&self.executed).push(phase.phase.clone());
        if std::mem::take(&mut *lock(&self.crash)) {
            panic!("the worker's process stopped mid-phase");
        }
        let text = phase
            .inputs
            .get("input")
            .and_then(|input| input.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        Ok(if text.contains("revised") {
            json!({"target": "accept", "verdict": "fine"})
        } else {
            json!({"target": "revise", "verdict": "needs work"})
        })
    }

    fn validate(&self, _: &PhaseInput, completion: &Value) -> Result<PhaseCompletion, String> {
        if completion.get("text").and_then(Value::as_str) == Some("bad") {
            return Err("the draft is not acceptable".into());
        }
        Ok(PhaseCompletion {
            route: completion
                .get("target")
                .and_then(Value::as_str)
                .map(str::to_owned),
            output: completion.clone(),
        })
    }

    fn report(&self, phase: &PhaseInput, completion: &PhaseCompletion) -> Result<Value, String> {
        Ok(json!({"phase": phase.phase, "route": completion.route}))
    }
}

/// The review workflow: a writer drafts, a check decides, an editor revises
/// until the check accepts.
pub fn review(extension: Arc<TestExtension>, version: &str) -> Definition {
    let phase = |name: &str, input, assignment: &str, tools: Vec<String>, contract| {
        use syzygy_runtime_engine::configuration::*;
        let agent = Arc::new(AgentSpec {
            name: name.into(),
            input,
            completion: Some(CompletionMode::Explicit),
            contract,
            description: String::new(),
            instructions: Instructions::Own(String::new()),
            model: ModelSetting::Any {
                default: "test-profile".into(),
                requires: Requirements::default(),
                overrides: Default::default(),
            },
            permissions: PermissionMode::ReadOnly.into(),
            compaction: Compaction::None.into(),
            capabilities: CapabilitySet::default().into(),
            application_tools: ToolSelection::new(tools).into(),
            skills: SkillSelection::default().into(),
            delegates: vec![].into(),
            delegation_budget: 0.into(),
            hooks: vec![],
            metadata: Value::Null,
        })
        .default_config();
        AgentPhase {
            agent,
            assignment: assignment.into(),
            reuse: ReusePolicy::Fresh,
        }
    };
    let writer = phase(
        "writer",
        InputKind::OneShot,
        "Draft the note.",
        vec!["submit".into(), "echo".into()],
        json!({"type": "object", "properties": {"text": {"type": "string"}}}),
    );
    let editor = phase(
        "editor",
        InputKind::Conversation,
        "Revise the draft.",
        vec!["echo".into()],
        Value::Null,
    );
    Definition::new(
        "review",
        version,
        "draft",
        vec![
            Phase::agent("draft", writer).with_required(&["text"]),
            Phase::deterministic("check"),
            Phase::agent("revise", editor),
            Phase::terminal("done", Outcome::Completed),
            Phase::terminal("failed", Outcome::Failed),
        ],
    )
    .route("draft", "check", &["check"])
    .route("check", "accept", &["done"])
    .route("check", "revise", &["revise"])
    .route("revise", "check", &["check.input"])
    .with_extension(extension)
}

pub struct ControlHost {
    pub script: Arc<Script>,
    pub workflows: Mutex<HashMap<String, Arc<Definition>>>,
    /// A role the spawn policy refuses.
    pub refused: Mutex<Option<String>>,
    pub jobs: AtomicUsize,
}

impl ControlHost {
    fn tool_set(&self, conversation: &Conversation) -> ToolSet {
        let spec = Agent::assignment(conversation);
        let allowed = spec
            .as_ref()
            .and_then(|spec| spec.config.tool_allowance())
            .map(|tools| {
                let mut allowed: BTreeSet<String> = tools.into_iter().collect();
                allowed.extend(CONTROL.iter().map(|&name| name.to_owned()));
                allowed
            });
        let mut set = ToolSet::with_policy("test", "Tools for tests.", allowed);
        let tool = |name: &str, operation, parameters| ToolSpec {
            name: name.into(),
            description: format!("The {name} test tool."),
            parameters,
            operation,
            strict: false,
        };
        let text = json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]});
        set.add(
            tool("echo", Operation::Read, text),
            |_: &ToolContext, arguments: &Map<String, Value>| {
                Ok(ToolOutcome::ok(
                    arguments["text"].as_str().unwrap_or_default(),
                ))
            },
        )
        .unwrap();
        set.add(
            tool("submit", Operation::Execute, json!({"type": "object"})),
            |context: &ToolContext, _: &Map<String, Value>| {
                let handle = format!("job-{}", context.call_id);
                Ok(ToolOutcome::pending(
                    format!("Submitted {handle}."),
                    Pending::new(handle, "job"),
                ))
            },
        )
        .unwrap();
        set.add(
            tool("steer", Operation::Write, json!({"type": "object"})),
            |context: &ToolContext, _: &Map<String, Value>| {
                let run = context.workflow.clone().expect("a phase agent steers");
                let steering = Steering {
                    id: "steer-1".into(),
                    text: "Focus on the error paths.".into(),
                    data: Value::Null,
                    actor: Some("operator-1".into()),
                };
                let epoch = context.engine.steer_workflow(&run, steering).unwrap();
                Ok(ToolOutcome::ok(format!("Steered to epoch {epoch}.")))
            },
        )
        .unwrap();
        set.add(
            tool("delegate", Operation::Execute, json!({"type": "object"})),
            |context: &ToolContext, _: &Map<String, Value>| {
                // A host's handler spawning under its own conversation, as
                // FCA's workflow launches do, rather than through a tool.
                let spawned = context
                    .engine
                    .spawn(
                        &context.conversation,
                        Spawn {
                            id: Some(format!("helper-{}", context.call_id)),
                            spec: Agent::new("helper", InputKind::OneShot),
                            assignment: assignment("Help with the task."),
                        },
                    )
                    .map_err(|error| ToolError::new(error.to_string()))?;
                Ok(ToolOutcome::ok(format!("Delegated to {}.", spawned.id)))
            },
        )
        .unwrap();
        set.add(
            tool("spawn", Operation::Execute, SpawnTool::parameters()),
            SpawnTool,
        )
        .unwrap();
        set.add(
            tool("ask", Operation::Interact, AskTool::parameters()),
            AskTool,
        )
        .unwrap();
        let contract = spec.as_ref().map(|spec| &spec.config.spec().contract);
        set.add(
            tool(
                "complete",
                Operation::Write,
                CompleteTool::parameters(contract),
            ),
            CompleteTool,
        )
        .unwrap();
        set.add(
            tool(
                "phase_complete",
                Operation::Write,
                PhaseCompleteTool::parameters(contract),
            ),
            PhaseCompleteTool,
        )
        .unwrap();
        let targets = spec
            .as_ref()
            .map(|spec| spec.message_targets.clone())
            .unwrap_or_default();
        set.add(
            tool(
                "message",
                Operation::Write,
                MessageTool::parameters(&targets),
            ),
            MessageTool,
        )
        .unwrap();
        let workflows = lock(&self.workflows);
        let definitions: Vec<&Definition> = workflows.values().map(Arc::as_ref).collect();
        set.add(
            tool(
                "launch",
                Operation::Execute,
                LaunchTool::parameters(&definitions),
            ),
            LaunchTool,
        )
        .unwrap();
        set
    }
}

impl Host for ControlHost {
    fn register(
        &self,
        conversation: &Conversation,
        tools: &ToolSet,
        _: Option<&syzygy_runtime_engine::configuration::AgentConfig>,
    ) -> Result<syzygy_runtime_engine::configuration::Registration, HostError> {
        syzygy_plain::Plain::register(
            conversation,
            Model {
                provider: Arc::clone(&self.script) as Arc<dyn Provider>,
                profile: "test-profile".into(),
                options: RequestOptions {
                    instructions: Some("Answer briefly.".into()),
                    ..RequestOptions::default()
                },
            },
            tools,
        )
    }

    fn catalog(&self, conversation: &Conversation) -> Result<Arc<ToolSet>, HostError> {
        Ok(Arc::new(self.tool_set(conversation)))
    }

    fn authorize_spawn(&self, _: &Conversation, spec: &mut Agent) -> Result<(), Denial> {
        if lock(&self.refused).as_deref() == Some(spec.config.spec().name.as_str()) {
            return Err(Denial::new(
                "unknown_role",
                format!("unknown sub-agent role: {:?}", spec.config.spec().name),
            ));
        }
        Ok(())
    }

    fn validate_result(&self, _: &Conversation, completion: &Value) -> Result<Value, String> {
        if completion.get("answer").is_none() {
            return Err("completion needs an answer".into());
        }
        Ok(completion.clone())
    }

    fn workflow(&self, id: &str) -> Result<Option<Arc<Definition>>, HostError> {
        Ok(lock(&self.workflows).get(id).cloned())
    }
}

pub struct Fixture {
    pub engine: Engine,
    pub log: Arc<dyn Log>,
    pub script: Arc<Script>,
    pub clock: Arc<ManualClock>,
    pub host: Arc<ControlHost>,
    pub extension: Arc<TestExtension>,
}

pub fn fixture(log: Arc<dyn Log>) -> Fixture {
    fixture_with(log, |_| {})
}

pub fn fixture_with(log: Arc<dyn Log>, adjust: impl FnOnce(&mut Settings)) -> Fixture {
    let script = Arc::new(Script::default());
    let clock = ManualClock::new();
    let extension = Arc::new(TestExtension::default());
    let host = Arc::new(ControlHost {
        script: Arc::clone(&script),
        workflows: Mutex::default(),
        refused: Mutex::default(),
        jobs: AtomicUsize::new(0),
    });
    let mut settings = Settings {
        poll: Duration::ZERO,
        flush: Duration::ZERO,
        clock: Arc::clone(&clock) as Arc<dyn Clock>,
        ..Settings::default()
    };
    adjust(&mut settings);
    let engine = Engine::new(
        Arc::clone(&log),
        "tests",
        Arc::clone(&host) as Arc<dyn Host>,
        settings,
    )
    .unwrap();
    let f = Fixture {
        engine,
        log,
        script,
        clock,
        host,
        extension,
    };
    f.register(review(Arc::clone(&f.extension), "1"));
    f
}

impl Fixture {
    /// Another engine over the same log, as a restarted process would have:
    /// the same host ports, no state carried over.
    pub fn restarted(&self) -> Engine {
        let settings = Settings {
            poll: Duration::ZERO,
            flush: Duration::ZERO,
            clock: Arc::clone(&self.clock) as Arc<dyn Clock>,
            ..Settings::default()
        };
        let host = Arc::clone(&self.host) as Arc<dyn Host>;
        Engine::new(Arc::clone(&self.log), "tests", host, settings).unwrap()
    }

    pub fn register(&self, definition: Definition) {
        lock(&self.host.workflows).insert(definition.id.clone(), Arc::new(definition));
    }

    pub fn chat(&self, id: &str) {
        assert!(
            self.engine
                .create_chat(id, Metadata::new(), Map::new())
                .unwrap()
        );
    }

    pub fn turn(&self, conversation: &str) -> TurnOutcome {
        match self.engine.turn(conversation).unwrap() {
            Turned::Ran(outcome) => outcome,
            Turned::Busy => panic!("{conversation} was busy"),
        }
    }

    /// Every entry id after the conversation's creation.
    pub fn ids(&self, conversation: &str) -> Vec<String> {
        self.engine
            .entries(conversation, Window::default())
            .unwrap()
            .into_iter()
            .skip(1)
            .map(|entry| entry.id)
            .collect()
    }

    pub fn texts(&self, conversation: &str) -> Vec<(String, String)> {
        self.engine
            .messages(conversation, Window::default())
            .unwrap()
            .into_iter()
            .map(|stored| {
                (
                    stored.id().to_owned(),
                    stored.message.content().text().to_owned(),
                )
            })
            .collect()
    }

    /// The structured result of a message.
    pub fn result(&self, conversation: &str, id: &str) -> Map<String, Value> {
        let messages = self
            .engine
            .messages(conversation, Window::default())
            .unwrap();
        let stored = messages
            .iter()
            .find(|stored| stored.id() == id)
            .unwrap_or_else(|| panic!("{conversation} has no message {id}"));
        stored
            .message
            .content()
            .result()
            .cloned()
            .unwrap_or_default()
    }

    /// The body of the entry with this id.
    pub fn entry(&self, conversation: &str, id: &str) -> Value {
        self.engine
            .entries(conversation, Window::default())
            .unwrap()
            .into_iter()
            .find(|entry| entry.id == id)
            .unwrap_or_else(|| panic!("{conversation} has no entry {id}"))
            .body
    }

    /// The entry a message answers.
    pub fn answers(&self, conversation: &str, id: &str) -> Option<String> {
        self.engine
            .entries(conversation, Window::default())
            .unwrap()
            .into_iter()
            .find(|entry| entry.id == id)
            .and_then(|entry| entry.answers)
    }

    /// The handle a spawn or launch call answered with.
    pub fn handle(&self, conversation: &str, call: &str) -> String {
        let result = self.result(conversation, &format!("result:{call}"));
        result["pending"]["handle"].as_str().unwrap().to_owned()
    }

    /// The texts of the newest model request.
    pub fn seen(&self) -> Vec<String> {
        let request = self.script.requests().pop().unwrap();
        texts_of(&request)
    }
}

pub fn texts_of(history: &[ModelItem]) -> Vec<String> {
    crate::support::texts_of(history)
}

/// A one-shot agent spec with a budget.
pub fn one_shot(role: &str, budget: u64) -> Agent {
    let mut spec = Agent::task(role, InputKind::OneShot);
    spec.delegation_budget = budget.into();
    Agent::bind(Arc::new(spec).default_config())
}

pub fn assignment(text: &str) -> Delivery {
    incoming("assignment", text, "parent")
}

pub fn count(counter: &AtomicUsize) -> usize {
    counter.load(Ordering::SeqCst)
}

pub fn set(values: &[&str]) -> HashSet<String> {
    values.iter().map(|&value| value.to_owned()).collect()
}
