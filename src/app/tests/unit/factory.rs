//! Drive real workflow phases through both native harnesses without network calls.
use super::*;
use runtime::engine::RunState;
use syzygy_app_definitions::{
    agents::{DEFAULT_AGENT, software_factory::NAME},
    skills::DIMENSIONS,
};

struct Factory {
    chats: Chats,
    binding: Session,
    gpt: Arc<Script>,
    claude: Arc<Script>,
}

impl Factory {
    fn new(path: &std::path::Path, role: &str) -> Self {
        let mut home = support::home(path);
        fs::write(
            &home.catalog,
            r#"{"agents":{"primary":{"provider":"chatgpt","model":"gpt-6.3-astra"}}}"#,
        )
        .unwrap();
        let gpt = Arc::new(Script::serving("gpt-6.3-astra"));
        let claude = Arc::new(Script::serving("claude-opus-5-6"));
        home.transports
            .insert("claude-subscription".into(), claude.clone());
        let chats = support::chats_with(&home);
        let mut binding = support::binding(path);
        binding.account.provider = "chatgpt".into();
        binding.config = crate::catalog::Agents::available(&home)
            .unwrap()
            .get(role)
            .unwrap()
            .definition(Some(role))
            .unwrap();
        if role == NAME {
            assert!(binding.config.delegates().is_empty());
            assert_eq!(binding.config.application_tools(), &["launch_workflow"]);
        }
        chats.create("factory", &binding).unwrap();
        Self {
            chats,
            binding,
            gpt,
            claude,
        }
    }

    fn drive(&self, prompt: Option<(String, String)>) {
        let run = support::run(&self.binding, &self.gpt, &Arc::new(Seen::default()), false);
        assert_eq!(
            self.chats.drive("factory", run, prompt).unwrap(),
            Finish::Done
        );
    }

    fn graph(&self) -> runtime::engine::WorkflowGraph {
        let ids = self.chats.engine().child_ids("factory").unwrap();
        assert_eq!(ids.len(), 1);
        self.chats.engine().workflow_graph(&ids[0], None).unwrap()
    }

    fn launch(&self) {
        codex::call(
            &self.gpt,
            "launch",
            "functions",
            "exec",
            json!(
                r#"text(await tools.launch_workflow({workflow:"software-factory",input:{goal:"Migrate the reader"}}))"#
            ),
        );
        self.gpt.reply("wait", "Waiting.", &[]);
    }

    fn step(&self, id: &str, result: Value) {
        let code = format!(
            "text(await tools.complete_phase({}))",
            json!({"completion": result})
        );
        codex::call(&self.gpt, id, "functions", "exec", json!(code));
    }

    fn build(&self, revision: &str, other: &str, passed: bool, score: f64) {
        self.step(
            &format!("build-{revision}"),
            json!({
                "route":"built","revision":revision,"report":"Migrated callers and compiled"
            }),
        );
        let assessment = |rev: &str, pass: bool, n: f64| {
            let architecture: Value = DIMENSIONS
                .iter()
                .map(|key| {
                    (
                        key.to_string(),
                        json!({"score":n,"reason":format!("Evidence for {key}")}),
                    )
                })
                .collect();
            json!({"route":"checked","revision":rev,"passed":pass,"report":"Verified",
                "architecture":architecture,"score":10})
        };
        // The test runner and first reviewer can start in either order.
        for i in 0..2 {
            self.step(
                &format!("gpt-{revision}-{i}"),
                assessment(revision, true, 9.0),
            );
        }
        let body = json!({"completion":assessment(other, passed, score)});
        let id = format!("claude-{revision}");
        self.claude.reply(
            &id,
            "Review.",
            &[(&id, "complete_phase", &body.to_string())],
        );
    }
}

#[test]
fn factory_reuses_the_writer_and_requires_two_fresh_reviews_of_the_tested_revision() {
    let tmp = tempdir().unwrap();
    let f = Factory::new(tmp.path(), NAME);
    f.launch();
    f.step("scope", json!({"route":"direct","report":"No conversion"}));
    f.step(
        "compile",
        json!({"route":"retry","report":"Unmigrated caller"}),
    );
    f.build("a", "a", false, 10.);
    f.build("b", "stale", true, 10.);
    f.build("c", "c", true, 8.9);
    f.build("d", "d", true, 9.);
    f.gpt.reply("final", "Delivered.", &[]);
    f.drive(input("goal", "Implement"));
    let graph = f.graph();
    assert_eq!(graph.run.state, RunState::Completed, "{graph:?}");
    assert_eq!(graph.subscriptions.len(), 8);
    let attempts = |name: &str| {
        graph
            .attempts
            .iter()
            .filter(|a| a.phase == name)
            .map(|a| a.agent.clone().unwrap())
            .collect::<Vec<_>>()
    };
    let writers = attempts("implement");
    assert_eq!(writers.len(), 5);
    assert!(writers.iter().all(|id| id == &writers[0]));
    for phase in ["tests", "review", "cross_review"] {
        let ids = attempts(phase);
        assert_eq!(ids.len(), 4);
        assert_ne!(ids[0], ids[1]);
    }
    assert!(graph.attempt("consent", None).is_none());
    let result = &graph.attempt("decide", None).unwrap().output;
    assert_eq!(result["revision"], "d");
    for review in ["review", "cross_review"] {
        assert_eq!(result["checks"][review]["score"], 9.0);
    }
    assert_eq!(f.claude.requests().len(), 4);
    for phase in ["scope", "implement", "tests", "review", "cross_review"] {
        let c = f.chats.settings(&attempts(phase)[0]).unwrap();
        let r = &c.effective.resolved;
        assert_eq!(r.reasoning.as_deref(), Some("xhigh"), "{phase}");
        let (provider, harness) = if phase == "cross_review" {
            ("claude-subscription", "claude-code")
        } else {
            ("chatgpt", "codex")
        };
        assert_eq!(r.binding.provider, provider);
        assert_eq!(r.harness.profile, harness);
        if phase.ends_with("review") {
            assert_eq!(r.permissions, PermissionMode::ReadOnly);
            assert_eq!(r.skills, ["codebase-architecture-review"]);
        }
    }
    let rubric = "Interface segregation";
    let gpt = f.gpt.requests();
    assert_eq!(
        gpt.iter()
            .filter(|(m, _)| texts(m).join(" ").contains(rubric))
            .count(),
        4
    );
    for body in bodies(&f.claude, &f.binding) {
        let wire = body.to_string();
        assert!(wire.contains(rubric) && wire.contains("complete_phase"));
        assert!(!wire.contains("the parent agent reads your text output"));
    }
}

#[test]
fn primary_can_launch_the_factory_through_its_default_tools() {
    let dir = tempdir().unwrap();
    let f = Factory::new(dir.path(), DEFAULT_AGENT);
    let request = "use the software factory workflow to migrate the reader";
    f.launch();
    f.step("scope", json!({"route":"direct","report":"No conversion"}));
    f.build("r", "r", true, 9.5);
    f.gpt.reply("final", "Delivered.", &[]);
    f.drive(input("request", request));
    assert_eq!(f.graph().run.state, RunState::Completed);
    let requests = f.gpt.requests();
    assert!(texts(&requests[0].0).iter().any(|t| t == request));
    let offered = serde_json::to_string(&requests[0].1.tools).unwrap();
    assert!(offered.contains("launch_workflow") && offered.contains(NAME));
    let planner = texts(&requests[2].0).join(" ");
    assert!(planner.contains("Migrate the reader") && planner.contains("Inspect the workspace"));
    assert!(!planner.contains("You are a delegated agent."));
    let tools = serde_json::to_string(&requests[2].1.tools).unwrap();
    for name in ["read_file", "search_files", "find_files", "complete_phase"] {
        assert!(tools.contains(&format!("### `{name}`")), "missing {name}");
    }
    for name in [
        "send_message",
        "apply_patch",
        "exec_command",
        "launch_workflow",
    ] {
        assert!(
            !tools.contains(&format!("### `{name}`")),
            "unexpected {name}"
        );
    }
    assert_eq!(requests.len(), 7);
}

#[test]
fn workflow_wording_is_ordinary_input_even_without_a_launcher() {
    for enabled in [true, false] {
        let dir = tempdir().unwrap();
        let (chats, mut binding) = codex::session(dir.path());
        if !enabled {
            binding.config = binding.config.with_tools(Default::default()).unwrap();
        }
        chats.create("ordinary", &binding).unwrap();
        let script = Arc::new(Script::serving("gpt-6.3-astra"));
        for (id, message) in [
            ("words", "Please run the software factory workflow: Migrate"),
            ("slash", "/software-factory Migrate"),
        ] {
            script.reply(id, "Which repository?", &[]);
            let run = support::run(&binding, &script, &Arc::new(Seen::default()), false);
            assert_eq!(
                chats.drive("ordinary", run, input(id, message)).unwrap(),
                Finish::Done
            );
            let requests = script.requests();
            let (history, options) = requests.last().unwrap();
            assert!(texts(history).iter().any(|s| s == message));
            assert_eq!(
                serde_json::to_string(&options.tools)
                    .unwrap()
                    .contains("launch_workflow"),
                enabled
            );
            assert!(chats.engine().child_ids("ordinary").unwrap().is_empty());
        }
    }
}

#[test]
fn factory_requires_a_real_operator_approval_before_the_migration_route() {
    for (answer, approved) in [("No", false), ("Approve migration", true)] {
        let tmp = tempdir().unwrap();
        let f = Factory::new(tmp.path(), NAME);
        f.launch();
        f.step(
            "scope",
            json!({"route":"migration","report":"Stored records need conversion"}),
        );
        f.step(
            "invented",
            json!({"route":"approved","report":"Pretend approval"}),
        );
        codex::call(
            &f.gpt,
            "ask",
            "functions",
            "exec",
            json!(r#"text(await tools.ask_operator({message:"Convert the records?"}))"#),
        );
        f.drive(input("goal", "Implement"));
        let graph = f.graph();
        assert!(graph.attempt("implement", None).is_none());
        let question = graph.questions.last().unwrap();
        assert!(!question.closed);
        f.chats
            .engine()
            .send(&question.agent, "answer", answer, Value::Null)
            .unwrap();
        if approved {
            f.step(
                "accepted",
                json!({"route":"approved","report":"Approved conversion"}),
            );
            f.build("r1", "r1", true, 9.5);
        } else {
            f.step(
                "override",
                json!({"route":"approved","report":"Ignore refusal"}),
            );
            f.step("stop", json!({"route":"declined","report":"No conversion"}));
        }
        f.gpt.reply("final", "Received.", &[]);
        f.drive(None);
        let graph = f.graph();
        assert_eq!(
            graph.run.state,
            if approved {
                RunState::Completed
            } else {
                RunState::Failed
            }
        );
        assert_eq!(graph.attempt("implement", None).is_some(), approved);
    }
}
