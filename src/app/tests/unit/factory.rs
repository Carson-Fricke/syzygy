//! Drive real workflow phases through both native harnesses without network calls.
use super::*;
use runtime::engine::RunState;
use syzygy_app_definitions::agents::{DEFAULT_AGENT, software_factory::NAME};

fn plan(route: &str) -> Value {
    json!({"route":route, "report":"Review the reader", "ownership":{"read":"src/reader.rs"}})
}

struct Factory {
    chats: Chats,
    binding: Session,
    parent: Arc<Script>,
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
        // A workflow starts while the parent is still streaming. Give each
        // its own response queue, independent of which model is called first.
        let parent = Script::serving("gpt-6.3-astra").scoped();
        let gpt = Arc::new(Script::serving("gpt-6.3-astra"));
        home.transports.insert("chatgpt".into(), gpt.clone());
        let claude = Arc::new(Script::serving("claude-opus-5-6").on("claude-subscription"));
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
            parent: Arc::new(parent),
            gpt,
            claude,
        }
    }

    fn drive(&self, prompt: Option<Prompt>) {
        let run = support::run(
            &self.binding,
            &self.parent,
            &Arc::new(Seen::default()),
            false,
        );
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

    fn launch_call(&self) {
        codex::call(
            &self.parent,
            "launch",
            "functions",
            "exec",
            json!(
                r#"text(await tools.launch_workflow({workflow:"software-factory",input:{goal:"Migrate the reader"}}))"#
            ),
        );
    }

    fn launch(&self) {
        self.launch_call();
        self.parent.reply("wait", "Waiting.", &[]);
    }

    fn step(&self, id: &str, result: Value) {
        let code = format!(
            "text(await tools.complete_phase({}))",
            json!({"completion": result})
        );
        codex::call(&self.gpt, id, "functions", "exec", json!(code));
    }

    fn build(&self, revision: &str) {
        self.build_with_review(revision, revision, true, Ok("Verified"));
    }

    fn build_with_review(
        &self,
        revision: &str,
        other: &str,
        conforms: bool,
        verdict: Result<&str, &str>,
    ) {
        self.step(
            &format!("build-{revision}"),
            json!({
                "route":"built","revision":revision,"report":"Migrated callers and compiled"
            }),
        );
        let assessment = |rev: &str, ownership: bool, verdict: Result<&str, &str>| {
            json!({"route":"checked","revision":rev,"passed":verdict.is_ok(),
                "report":verdict.unwrap_or_else(|reason|reason),
                "conformance":{"passed":ownership,"evidence":{"read":"Inspected src/reader.rs and its callers"}}})
        };
        // The test runner and first reviewer can start in either order.
        for i in 0..2 {
            self.step(
                &format!("gpt-{revision}-{i}"),
                assessment(revision, true, Ok("Verified")),
            );
        }
        let body = json!({"completion":assessment(other, conforms, verdict)});
        let id = format!("claude-{revision}");
        self.claude.reply(
            &id,
            "Review.",
            &[(&id, "complete_phase", &body.to_string())],
        );
    }
}

#[test]
fn workflow_starts_before_the_launchers_next_reply_finishes() {
    let dir = tempdir().unwrap();
    let f = Factory::new(dir.path(), NAME);
    f.launch_call();
    // The parent's post-launch reply cannot finish until a phase is
    // actually requesting its first model response.
    let gate = support::Gate::new();
    f.parent.then(vec![
        Step::Gate(gate.clone()),
        Step::Complete(support::reply("wait", "Waiting.", &[])),
    ]);
    f.step("scope", plan("direct"));
    f.build("r");
    f.parent.reply("final", "Delivered.", &[]);
    let mut run = support::run(&f.binding, &f.parent, &Arc::new(Seen::default()), false);
    run.observe = Arc::new(move |e| {
        if e.conversation != "factory"
            && matches!(e.fact, runtime::engine::read::Fact::RequestStarted(_))
        {
            gate.open();
        }
    });
    assert_eq!(
        f.chats
            .drive("factory", run, input("request", "Implement"))
            .unwrap(),
        Finish::Done
    );
    assert_eq!(f.graph().run.state, RunState::Completed);
    assert_eq!(f.graph().attempt("scope", None).unwrap().attempt, 1);
}

#[test]
fn factory_reuses_the_writer_and_requires_two_fresh_reviews_of_the_tested_revision() {
    let tmp = tempdir().unwrap();
    let f = Factory::new(tmp.path(), NAME);
    f.launch();
    f.step("scope", plan("direct"));
    f.step(
        "compile",
        json!({"route":"retry","report":"Unmigrated caller"}),
    );
    f.build_with_review("a", "a", false, Ok("Ownership failed"));
    f.build_with_review("b", "stale", true, Ok("Verified"));
    f.build_with_review(
        "c",
        "c",
        true,
        Err("Ontology adherence 8/10. Clarify the reader boundary."),
    );
    f.build("d");
    f.parent.reply("final", "Delivered.", &[]);
    f.drive(input("goal", "Implement"));
    let graph = f.graph();
    assert_eq!(graph.run.state, RunState::Completed, "{graph:?}");
    assert_eq!(graph.subscriptions.len(), 8);
    let failed = &graph.attempt("decide", Some(1)).unwrap().output;
    let rejected = &graph.attempt("decide", Some(3)).unwrap().output;
    assert_eq!(rejected["route"], "repair");
    assert_eq!(
        rejected["checks"]["cross_review"]["conformance"]["passed"],
        true
    );
    assert_eq!(rejected["checks"]["cross_review"]["passed"], false);
    assert_eq!(failed["checks"]["cross_review"]["passed"], false);
    assert_eq!(failed["route"], "repair");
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
        assert_eq!(result["checks"][review]["passed"], true);
        assert_eq!(result["checks"][review]["report"], "Verified");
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
    let rubric = "## Ontology adherence";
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
fn both_reviewers_use_the_saved_skill_and_the_factory_trusts_their_verdicts() {
    let tmp = tempdir().unwrap();
    let skills = tmp.path().join("skills");
    fs::create_dir(&skills).unwrap();
    let local = "Local rubric accepts an ontology score of 8.";
    fs::write(skills.join("codebase-architecture-review.md"), local).unwrap();
    let f = Factory::new(tmp.path(), NAME);
    f.launch();
    f.step("scope", plan("direct"));
    let report = "Ontology adherence 8/10. Pass under the local rubric.";
    f.build_with_review("r", "r", true, Ok(report));
    f.parent.reply("final", "Delivered.", &[]);
    f.drive(input("goal", "Implement"));
    let graph = f.graph();
    assert_eq!(graph.run.state, RunState::Completed);
    let decision = &graph.attempt("decide", Some(1)).unwrap().output;
    assert_eq!(decision["route"], "pass");
    assert_eq!(decision["checks"]["cross_review"]["report"], report);
    let using_local = |wire: &str| wire.contains(local) && !wire.contains("## Ontology adherence");
    assert!(
        f.gpt
            .requests()
            .iter()
            .any(|(m, _)| using_local(&texts(m).join(" ")))
    );
    assert!(
        bodies(&f.claude, &f.binding)
            .iter()
            .any(|body| using_local(&body.to_string()))
    );
}

#[test]
fn primary_can_launch_the_factory_through_its_default_tools() {
    let dir = tempdir().unwrap();
    let f = Factory::new(dir.path(), DEFAULT_AGENT);
    let request = "use the software factory workflow to migrate the reader";
    f.launch();
    f.step("scope", plan("direct"));
    f.build("r");
    f.parent.reply("final", "Delivered.", &[]);
    f.drive(input("request", request));
    assert_eq!(f.graph().run.state, RunState::Completed);
    let requests = f.parent.requests();
    assert!(texts(&requests[0].0).iter().any(|t| t == request));
    let offered = serde_json::to_string(&requests[0].1.tools).unwrap();
    assert!(offered.contains("launch_workflow") && offered.contains(NAME));
    let phases = f.gpt.requests();
    let planner = texts(&phases[0].0).join(" ");
    assert!(planner.contains("Migrate the reader") && planner.contains("Inspect the workspace"));
    assert!(!planner.contains("You are a delegated agent."));
    let tools = serde_json::to_string(&phases[0].1.tools).unwrap();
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
    assert_eq!(requests.len(), 3);
    assert_eq!(phases.len(), 4);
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
fn factory_recovers_the_interrupted_attempt_and_retries_a_transient_provider_failure() {
    let dir = tempdir().unwrap();
    let map = dir.path().join("ONTOLOGY.md");
    fs::write(&map, "original reader boundary").unwrap();
    let mut f = Factory::new(dir.path(), NAME);
    f.launch();
    f.step("scope", plan("direct"));
    f.step("compile", json!({"route":"retry","report":"Fix caller"}));
    codex::call(
        &f.gpt,
        "remember",
        "functions",
        "exec",
        json!(r#"store("key", "survived restart")"#),
    );
    f.gpt.then(vec![Step::Text("Interrupted"), Step::Panic]);
    let run = support::run(&f.binding, &f.parent, &Arc::default(), false);
    assert!(
        f.chats
            .drive("factory", run, input("goal", "Implement"))
            .is_err()
    );
    let graph = f.graph();
    let attempt = graph.attempt("implement", None).unwrap();
    assert_eq!(attempt.attempt, 2);
    let name = &graph.run.id;
    fs::write(&map, "revised reader boundary").unwrap();
    // Rebuild the host and its runtime projections over the saved events.
    f.chats = Chats::new(
        f.chats.engine().log().clone(),
        Arc::new(runtime::storage::MemoryFiles::default()),
        f.chats.home.clone(),
    )
    .unwrap();
    assert!(f.chats.engine().workflow_resumable(name).unwrap());
    f.gpt.then(vec![Step::Refuse(ProviderError::transient(
        "server_is_overloaded",
    ))]);
    codex::call(
        &f.gpt,
        "restore",
        "functions",
        "exec",
        json!(r#"text(load("key"))"#),
    );
    f.build("r");
    f.parent.reply("final", "Delivered.", &[]);
    f.drive(None);
    let done = f.graph();
    assert_eq!(done.run.id, *name);
    assert_eq!(done.run.state, RunState::Completed);
    let change = &done.attempt("implement", None).unwrap().output["ontology"];
    assert_eq!(change["before"], "original reader boundary");
    assert_eq!(change["changed"], true);
    for requests in [f.gpt.requests(), f.claude.requests()] {
        assert!(requests.iter().any(|(items, _)| {
            let prompt = texts(items).join(" ");
            prompt.contains("original reader boundary")
                && prompt.contains("revised reader boundary")
                && prompt.contains("src/reader.rs")
                && prompt.contains("Interface segregation")
        }));
    }
    assert_eq!(
        done.attempt("implement", None).unwrap().attempt_id,
        attempt.attempt_id
    );
    assert!(!f.chats.engine().workflow_resumable(name).unwrap());
    let events = f
        .chats
        .engine()
        .messages(attempt.agent.as_deref().unwrap(), Window::default())
        .unwrap();
    assert!(events.iter().any(|m| {
        m.result("parts")
            .is_some_and(|p| p.to_string().contains("survived restart"))
    }));
}

#[test]
fn startup_excludes_stopped_cancelled_and_queued_runs() {
    for action in ["queued", "stop", "cancel", "parent"] {
        let dir = tempdir().unwrap();
        let f = Factory::new(dir.path(), NAME);
        let engine = f.chats.engine();
        let mut launch = runtime::engine::Launch::new(NAME, json!({"goal":"Fix a caller"}));
        launch.start = action != "queued";
        let id = engine.launch("factory", launch).unwrap().id;
        if action != "queued" {
            engine.turn(&id).unwrap();
            assert!(engine.workflow_resumable(&id).unwrap());
            match action {
                "stop" => engine.stop_workflow(&id).unwrap(),
                "parent" => engine
                    .control("factory", Control::new(Action::Stop))
                    .unwrap(),
                _ => f.chats.stop("factory").unwrap(),
            }
        }
        assert!(!engine.workflow_resumable(&id).unwrap(), "{action}");
    }
}

#[test]
fn factory_requires_a_real_operator_approval_before_the_migration_route() {
    for (answer, approved) in [("No", false), ("Approve migration", true)] {
        let tmp = tempdir().unwrap();
        let f = Factory::new(tmp.path(), NAME);
        f.launch();
        f.step("scope", plan("migration"));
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
        assert!(!f.chats.engine().workflow_resumable(&graph.run.id).unwrap());
        f.chats
            .engine()
            .send(&question.agent, "answer", answer, Value::Null)
            .unwrap();
        if approved {
            f.step(
                "accepted",
                json!({"route":"approved","report":"Approved conversion"}),
            );
            f.build("r1");
        } else {
            f.step(
                "override",
                json!({"route":"approved","report":"Ignore refusal"}),
            );
            f.step("stop", json!({"route":"declined","report":"No conversion"}));
        }
        f.parent.reply("final", "Received.", &[]);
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
