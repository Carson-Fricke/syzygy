//! The CLI lists, shows and refuses saved chats without credentials. Each test
//! keeps its chats in a schema of its own in the test database, written by
//! the conversation engine as the app writes them.

use std::{
    env, fs,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    process::{Command, Output},
    sync::Arc,
};

use postgres::{Client, NoTls};
use runtime::{
    contracts::model::{
        Frame, ModelReply, ProviderError, ServedModel, Support, ToolCall, ToolInput, Transport,
    },
    engine::{
        Conversation, Engine, Host, HostError, Operation, Settings, ToolContext, ToolError,
        ToolOutcome, ToolSet, ToolSpec, Window, configuration::*,
    },
    postgres::PostgresLog,
};
use serde_json::{Map, Value, json};
use tempfile::tempdir;
use uuid::Uuid;

/// The log workspace the app keeps its chats in.
const WORKSPACE: &str = "syzygy";

#[path = "../src/sessions.rs"]
#[allow(dead_code)]
mod sessions;

#[test]
fn desktop_shell_keeps_stdin_and_exit_output_across_hosts() {
    use runtime::{
        engine::{Action, Control, JobState},
        storage::Query,
    };
    use std::time::{Duration, Instant};
    use syzygy_local_tools::shell::{self, InteractiveSessions, Owner};
    let schema = Schema::new();
    let tmp = tempdir().unwrap();
    let client = || {
        sessions::Sessions::new(
            &schema.url,
            env::var_os("SYZYGY_TEST_SESSION_APP")
                .unwrap_or_else(|| env!("CARGO_BIN_EXE_syzygy").into())
                .into(),
        )
    };
    let owner = || Owner {
        engine: schema.engine(reply("", Value::Null, "unused", "{}"), stopping("unused")),
        conversation: "chat".into(),
    };
    owner()
        .engine
        .create_chat("chat", Default::default(), Map::new())
        .unwrap();
    let argv = if cfg!(windows) {
        vec![
            "pwsh",
            "-NoProfile",
            "-Command",
            "$s=[Console]::ReadLine(); Write-Output ('received '+$s); exit 17",
        ]
    } else {
        vec!["sh", "-c", "read line; echo received $line; exit 17"]
    };
    let command = shell::Command {
        argv: argv.into_iter().map(String::from).collect(),
        cwd: tmp.path().into(),
        permissions: PermissionMode::Autonomous,
        limit: shell::Limit {
            duration: Duration::from_millis(40),
            bytes: 4096,
        },
    };
    let (session, first) = client().open(&command, &owner()).unwrap();
    let id = session.unwrap();
    assert!(first.running);
    let mut other = owner();
    other.conversation = "other".into();
    assert!(
        client()
            .poll(&other, &id, "wrong\n", Duration::ZERO)
            .is_err()
    );
    assert!(
        syzygy_local_tools::process::LocalShell::sweep(&owner().engine)
            .unwrap()
            .is_empty()
    );
    let result = client()
        .poll(&owner(), &id, "value\n", Duration::from_secs(10))
        .unwrap();
    assert!(!result.running);
    assert_eq!(result.code, Some(17));
    assert_eq!(result.output.trim(), "received value");
    assert_eq!(
        client().poll(&owner(), &id, "", Duration::ZERO).unwrap(),
        result
    );

    // Stop must still reach a command while another client is in a long poll.
    let controller = owner();
    let engine = &controller.engine;
    let id = client().open(&command, &controller).unwrap().0.unwrap();
    let job = syzygy_local_tools::process::session_job_id("chat", &id);
    let (session, reader) = (client(), owner());
    let poll = std::thread::spawn(move || session.poll(&reader, &id, "", Duration::from_secs(30)));
    let deadline = Instant::now() + Duration::from_secs(10);
    while engine
        .log()
        .read(
            &Query::conversation(WORKSPACE, "chat")
                .kinds(&["shell.poll"])
                .metadata(&[("session", &job)]),
        )
        .unwrap()
        .is_empty()
    {
        assert!(Instant::now() < deadline, "poll did not reach the session");
        std::thread::sleep(Duration::from_millis(25));
    }
    engine.control("chat", Control::new(Action::Stop)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    while engine.job(&job).unwrap().unwrap().state == JobState::Running || !poll.is_finished() {
        assert!(
            Instant::now() < deadline,
            "stop was blocked by the long poll"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!poll.join().unwrap().is_ok_and(|p| p.running));

    let mut done = command;
    done.argv.pop();
    done.argv.push(if cfg!(windows) {
        "Start-Sleep -Milliseconds 150; Write-Output final; exit 101".into()
    } else {
        "sleep 0.15; echo final; exit 101".into()
    });
    let (id, _) = client().open(&done, &owner()).unwrap();
    let id = id.unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let result = client().poll(&owner(), &id, "", Duration::ZERO).unwrap();
    assert_eq!(result.code, Some(101));
    assert_eq!(result.output.trim(), "final");
    assert!(
        client()
            .poll(&owner(), &id, "late", Duration::ZERO)
            .is_err()
    );
}

/// The test database from `SYZYGY_TEST_DATABASE_URL`, or from the `.env` file
/// that `scripts/postgres.ps1` writes at the repository root.
fn database_url() -> String {
    if let Ok(url) = env::var("SYZYGY_TEST_DATABASE_URL") {
        return url;
    }
    let settings = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.env");
    fs::read_to_string(settings)
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                line.trim()
                    .strip_prefix("SYZYGY_TEST_DATABASE_URL=")
                    .map(str::to_owned)
            })
        })
        .expect("start the test database with ./scripts/postgres.ps1")
}

/// A schema that exists for one test, and the URL that points the CLI at it.
struct Schema {
    name: String,
    url: String,
    admin: Client,
}

impl Schema {
    fn new() -> Self {
        let server = database_url();
        let mut admin = Client::connect(&server, NoTls).unwrap();
        let name = format!("test_{}", Uuid::new_v4().simple());
        admin
            .batch_execute(&format!("CREATE SCHEMA {name}"))
            .unwrap();
        let url = format!("{server}?options=-c%20search_path%3D{name}");
        Self { name, url, admin }
    }

    /// The app's chats, with a model that answers `reply` and the host's
    /// `tools`.
    fn engine(&self, reply: ModelReply, tools: ToolSet) -> Engine {
        let log = Arc::new(PostgresLog::connect(&self.url).unwrap());
        let host = Seeder {
            reply,
            tools: Arc::new(tools),
        };
        Engine::new(log, WORKSPACE, Arc::new(host), Settings::default()).unwrap()
    }

    fn command(&self, home: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_syzygy"));
        command
            .env("SYZYGY_HOME", home)
            .env("SYZYGY_DATABASE_URL", &self.url);
        command
    }
}

impl Drop for Schema {
    fn drop(&mut self) {
        let _ = self
            .admin
            .batch_execute(&format!("DROP SCHEMA {} CASCADE", self.name));
    }
}

/// Plays one reply.
struct Scripted(ModelReply, ProviderBinding);

impl Transport for Scripted {
    fn wire(&self) -> runtime::contracts::model::WireKind {
        runtime::contracts::model::WireKind::OpenAiResponses
    }
    fn model_id(&self) -> Option<&str> {
        Some(&self.1.model_id)
    }
    fn connection(&self) -> &str {
        &self.1.account
    }

    fn support(&self) -> Support {
        Support::default()
    }

    fn send(
        &self,
        body: runtime::contracts::model::Body,
        account: &runtime::contracts::model::Account,
    ) -> Result<runtime::contracts::model::EventStream, ProviderError> {
        body.frames(account, |_, _| {
            let reply = Frame::Completed(self.0.clone());
            Ok(Box::new(std::iter::once(Ok(reply))))
        })
    }
}

/// Writes a chat's turns as the app would, with a scripted model.
struct Seeder {
    reply: ModelReply,
    tools: Arc<ToolSet>,
}

impl Host for Seeder {
    fn resources(
        &self,
        _: &Conversation,
        c: Option<&Configuration>,
    ) -> Result<Resources, HostError> {
        let c = c.unwrap();
        let b = c.effective.resolved.binding.clone();
        Ok(Resources {
            actor: "operator".into(),
            config: c.config.clone(),
            facts: c.facts.clone(),
            providers: [(
                b.clone(),
                runtime::engine::Model {
                    profile: c.config.model().clone(),
                    provider: Arc::new(Scripted(self.reply.clone(), b.clone())),
                    options: Default::default(),
                },
            )]
            .into(),
            policy: Arc::new(syzygy_app_definitions::Operator),
            registry: Arc::new(registry(&b, &self.tools)),
        })
    }
}
fn registry(binding: &ProviderBinding, tools: &ToolSet) -> Registries {
    let mut r = Registries {
        plain: "plain".into(),
        ..Default::default()
    };
    r.harnesses
        .register(Arc::new(syzygy_plain::Plain::default()))
        .unwrap();
    r.register_model(
        &binding.provider,
        &binding.account,
        syzygy_harness::catalog::model_facts(&ServedModel {
            id: binding.model_id.clone(),
            name: binding.model_id.clone(),
            context_window: 10_000,
            max_context_window: None,
            output_limit: 512,
            default_reasoning: None,
            default_fast: false,
            support: Support::default(),
        }),
    );
    r.accounts.push(Account {
        provider: binding.provider.clone(),
        fingerprint: binding.account.clone(),
    });
    r.tool_calling
        .insert((binding.provider.clone(), binding.model_id.clone()));
    let row = ProviderModel {
        contract: None,
        model: binding.model_id.clone(),
        id: binding.model_id.clone(),
        wire: WireKind::OpenAiResponses,
        support: Support {
            tool_choice: true,
            max_output_tokens: true,
            json_output: true,
            reasoning: vec![],
            provider_tools: vec![],
            freeform_tools: false,
            provider_typed_tools: vec![],
            media: vec![],
            prompt: Placement::Instructions,
            context_management: false,
            ..Support::default()
        },
    };
    r.providers.insert(
        binding.provider.clone(),
        ProviderSpec {
            id: binding.provider.clone(),
            endpoint: "https://example.invalid".parse().unwrap(),
            auth: AuthKind::SignIn("chatgpt".into()),
            models: ModelSource::Listed(vec![row]),
        },
    );
    for tool in tools.registered() {
        r.tools.insert(tool.declaration.name().to_owned(), tool);
    }
    r
}

/// The workspace tool `name`, which stops the process if it runs.
fn stopping(name: &str) -> ToolSet {
    let mut tools = ToolSet::new("workspace", "Local coding tools.");
    let spec = ToolSpec {
        name: name.into(),
        description: "A workspace tool.".into(),
        parameters: json!({"type": "object"}),
        operation: Operation::Read,
        strict: false,
    };
    let stop = |_: &ToolContext, _: &Map<String, Value>| -> Result<ToolOutcome, ToolError> {
        panic!("the process stopped mid-call")
    };
    tools.add(spec, stop).unwrap();
    tools
}

fn reply(text: &str, replay: Value, call: &str, arguments: &str) -> ModelReply {
    ModelReply {
        id: "reply".into(),
        text: text.into(),
        calls: vec![ToolCall {
            assignment: None,
            call_id: "call".into(),
            namespace: None,
            name: call.into(),
            input: ToolInput::Function {
                arguments: arguments.into(),
            },
        }],
        replay,
        usage: None,
    }
}

#[test]
fn plain_host_grants_preserve_the_profile_and_model_summary() {
    use runtime::engine::{Compaction, ContextPolicy, Model};
    let key = "review".to_owned();
    let binding = ProviderBinding {
        provider: "test".into(),
        model_id: "scripted".into(),
        account: "test-connection".into(),
    };
    let summary = Compaction {
        policy: ContextPolicy::default(),
        instructions: "Retain review findings.".into(),
    };
    let model = Model {
        profile: key.clone(),
        provider: Arc::new(Scripted(
            reply("ok", Value::Null, "read", "{}"),
            binding.clone(),
        )),
        options: Default::default(),
    };
    let workspace = tempdir().unwrap();
    let resources = syzygy_plain::resources(
        "reader".into(),
        syzygy_coding_agent::coding(key.clone(), None),
        syzygy_local_tools::environment::facts(workspace.path().into(), PermissionMode::Ask),
        Arc::new(stopping("read")),
        vec![syzygy_plain::Grant {
            binding: binding.clone(),
            key: key.clone(),
            model,
            summary: Some(summary.clone()),
            reasoning: vec![],
        }],
    )
    .unwrap();
    let registry = resources.registry;
    let facts = &registry.models[&(
        binding.provider.clone(),
        binding.account.clone(),
        key.clone(),
    )];
    assert_eq!(facts.default_harness, "plain");
    assert_eq!(registry.plain, facts.default_harness);
    assert_eq!(
        registry
            .harnesses
            .get(&registry.plain)
            .unwrap()
            .summary(facts),
        Some(summary)
    );
    assert!(resources.providers.contains_key(&binding));
    assert!(registry.tools.contains_key("read"));
    assert!(resources.policy.check_actor("reader").is_ok());
    assert!(resources.policy.check_actor("other").is_err());
}

/// A chat bound as the app binds one.
fn create(engine: &Engine, chat: &str, binding: Value, tool: &str) {
    let bound = ProviderBinding {
        provider: binding["provider"].as_str().unwrap().into(),
        model_id: binding["model"].as_str().unwrap().into(),
        account: binding["connection"].as_str().unwrap().into(),
    };
    let r = registry(&bound, &stopping(tool));
    let config = syzygy_coding_agent::coding(bound.model_id, None)
        .with_harness(HarnessPick::Plain)
        .unwrap()
        .with_capabilities(CapabilitySet::default())
        .unwrap()
        .with_tools(ToolSelection::new([tool.into()]))
        .unwrap();
    let facts = syzygy_local_tools::environment::facts(
        binding["workspace"].as_str().unwrap().into(),
        PermissionMode::Ask,
    );
    engine
        .create_configured(
            chat,
            &config,
            facts,
            &Authority {
                registries: &r,
                actor: "operator",
                policy: &syzygy_app_definitions::Operator,
            },
        )
        .unwrap();
}

fn entries(engine: &Engine, chat: &str) -> usize {
    engine.entries(chat, Window::default()).unwrap().len()
}

fn text(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn cli_show_hides_runtime_estimates_but_keeps_prompts_and_other_notices() {
    use runtime::{
        contracts::session::{MessageContent, MessageDirection, SessionMessage},
        engine::{Delivery, sources},
    };
    let schema = Schema::new();
    let tmp = tempdir().unwrap();
    let engine = schema.engine(reply("", Value::Null, "read", "{}"), stopping("read"));
    let binding = json!({"provider": "chatgpt", "workspace": tmp.path(),
        "connection": "test-connection", "model": "test-model"});
    create(&engine, "local", binding, "read");
    let estimate = "Context usage estimate; tokenization is approximate. The runtime checkpoints at its capacity threshold.";
    engine.send("local", "turn", estimate, Value::Null).unwrap();
    let usage = json!({"context_usage": {
        "window_tokens": 1000, "estimated_input_tokens": 600, "estimated_used_percent": 60.0,
        "reserved_output_tokens": 100, "reserved_safety_tokens": 50, "remaining_input_tokens": 250
    }});
    for (id, text, data) in [
        ("estimate", estimate, usage),
        ("status", "Waiting for input", Value::Null),
    ] {
        let content = MessageContent::new(
            text,
            sources::RUNTIME,
            None,
            data.as_object().cloned(),
            vec![],
        )
        .unwrap();
        let message =
            SessionMessage::new(id, MessageDirection::Incoming, Arc::new(content), 0).unwrap();
        engine
            .deliver("local", Delivery::new(message, sources::RUNTIME))
            .unwrap();
    }
    let displayed = text(
        schema
            .command(tmp.path())
            .args(["show", "local"])
            .output()
            .unwrap(),
    );
    assert!(
        displayed.contains(&format!("You: {estimate}")),
        "{displayed}"
    );
    assert!(
        displayed.contains("Notice: Waiting for input"),
        "{displayed}"
    );
    assert_eq!(displayed.matches(estimate).count(), 1, "{displayed}");
}

#[test]
fn cli_lists_and_shows_a_cut_off_turn_without_credentials() {
    let schema = Schema::new();
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let run = |args: &[&str]| schema.command(&home).args(args).output().unwrap();
    assert!(text(run(&["list"])).is_empty());
    let replay = json!({"raw": "private-replay-only"});
    let reading = reply("Reading", replay, "read", "{}");
    let engine = schema.engine(reading, stopping("read"));
    let binding = json!({"provider": "chatgpt", "workspace": tmp.path(),
        "connection": "test-connection", "model": "test-model"});
    create(&engine, "local", binding, "read");
    engine
        .send("local", "turn", "Please read main.rs", Value::Null)
        .unwrap();
    assert!(catch_unwind(AssertUnwindSafe(|| engine.turn("local"))).is_err());
    let recorded = entries(&engine, "local");

    let listed = text(run(&["list"]));
    assert!(listed.contains("local") && listed.contains("test-model"));
    let displayed = text(run(&["show", "local"]));
    for line in [
        "You: Please read main.rs",
        "Assistant: Reading",
        "Requested read (call)",
        "Started call",
    ] {
        assert!(displayed.contains(line), "{displayed}");
    }
    assert!(!displayed.contains("private-replay-only"));
    // Resuming opens the chat's provider before it seals or runs anything.
    let resumed = run(&["resume", "local"]);
    assert!(!resumed.status.success());
    assert_eq!(entries(&engine, "local"), recorded);
}

#[test]
fn claude_profile_needs_an_api_key_before_starting_or_resuming_work() {
    let schema = Schema::new();
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let keyless = |args: &[&str]| {
        schema
            .command(&home)
            .env_remove("ANTHROPIC_API_KEY")
            .current_dir(tmp.path())
            .args(args)
            .output()
            .unwrap()
    };
    let needs_key = |output: &std::process::Output| {
        !output.status.success()
            && String::from_utf8_lossy(&output.stderr).contains("set ANTHROPIC_API_KEY")
    };
    let start = keyless(&[
        "chat",
        "--provider",
        "claude",
        "--model",
        "claude-sonnet-5-5",
        "hi",
    ]);
    assert!(needs_key(&start));

    let listing = reply("", Value::Null, "list", r#"{"path":"."}"#);
    let engine = schema.engine(listing, stopping("list"));
    assert!(engine.chats().unwrap().is_empty());
    let binding = json!({"provider": "claude", "model": "claude-sonnet-5-5",
        "workspace": tmp.path(), "connection": "other"});
    create(&engine, "claude-chat", binding, "list");
    engine
        .send("claude-chat", "turn", "List files", Value::Null)
        .unwrap();
    // The reply lands and its call starts, then the process stops mid-call.
    assert!(catch_unwind(AssertUnwindSafe(|| engine.turn("claude-chat"))).is_err());
    let recorded = entries(&engine, "claude-chat");
    assert!(needs_key(&keyless(&["resume", "claude-chat"])));
    assert_eq!(entries(&engine, "claude-chat"), recorded);
}
