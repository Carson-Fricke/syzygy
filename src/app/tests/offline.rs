//! The CLI inspects, reconciles and refuses saved turns without credentials.
//! Each test keeps its chats in a schema of its own in the test database.

use std::{
    env, fs,
    path::Path,
    process::{Command, Output},
};

use postgres::{Client, NoTls};
use runtime::{
    conversation::{Log, Status, Timeline, WORKSPACE},
    postgres::PostgresLog,
    storage::{NewEntry, Write},
};
use serde_json::{Value, json};
use tempfile::tempdir;
use uuid::Uuid;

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

    fn timeline(&self) -> Timeline<PostgresLog> {
        Timeline::new(PostgresLog::connect(&self.url).unwrap())
    }

    /// Commit entries the way an interrupted run would have left them.
    fn seed(&self, chat: &str, entries: &[(&str, &str, Value)]) {
        let log = PostgresLog::connect(&self.url).unwrap();
        for (id, kind, body) in entries {
            let entry = [NewEntry::new(*id, *kind, body.clone())];
            log.append(
                WORKSPACE,
                &[Write {
                    conversation: chat,
                    after: None,
                    entries: &entry,
                }],
            )
            .unwrap();
        }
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

fn text(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn reply(id: &str, text: &str, replay: Value, call: Value) -> (String, &'static str, Value) {
    let message = format!("reply:{id}");
    let body = json!({"id":message,"body":{"direction":"outgoing","state":"complete",
        "id":id,"text":text,"replay":replay,"calls":[call]}});
    (message, "message", body)
}

#[test]
fn cli_can_inspect_and_reconcile_a_saved_turn_without_credentials() {
    let schema = Schema::new();
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let run = |args: &[&str]| schema.command(&home).args(args).output().unwrap();
    assert!(text(run(&["list"])).is_empty());
    let mut timeline = schema.timeline();
    timeline.bind("local",&json!({
        "provider":"chatgpt", "workspace":tmp.path(), "connection":"test-connection","model":"test-model"
    })).unwrap();
    timeline
        .start("local", "turn", "Please read main.rs")
        .unwrap();
    drop(timeline);
    let (id, kind, body) = reply(
        "reply",
        "Reading",
        json!({"raw":"private-replay-only"}),
        json!({"call_id":"call","name":"read","namespace":"workspace",
            "input":{"kind":"function","arguments":"{}"}}),
    );
    schema.seed(
        "local",
        &[
            (&id, kind, body),
            (
                "started:call",
                "event",
                json!({"type":"started","call_id":"call"}),
            ),
        ],
    );

    let listed = text(run(&["list"]));
    assert!(listed.contains("local") && listed.contains("test-model"));
    let displayed = text(run(&["show", "local"]));
    assert!(displayed.contains("Please read main.rs") && displayed.contains("Started call"));
    assert!(!displayed.contains("private-replay-only"));
    let resumed = run(&["resume", "local"]);
    assert!(!resumed.status.success());
    assert!(String::from_utf8_lossy(&resumed.stderr).contains("syzygy resolve"));
    text(run(&[
        "resolve",
        "local",
        "call",
        "--result",
        "verified receipt",
    ]));
    assert!(text(run(&["show", "local"])).contains("verified receipt"));
    assert_eq!(schema.timeline().status("local").unwrap(), Status::Runnable);
}

#[test]
fn claude_profile_checks_the_subscription_before_starting_or_resuming_work() {
    let schema = Schema::new();
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let without_claude = |args: &[&str]| {
        schema
            .command(&home)
            .env("PATH", tmp.path())
            .current_dir(tmp.path())
            .args(args)
            .output()
            .unwrap()
    };
    let start = without_claude(&[
        "chat",
        "--provider",
        "claude-code",
        "--model",
        "sonnet",
        "hi",
    ]);
    assert!(!start.status.success());
    assert!(String::from_utf8_lossy(&start.stderr).contains("install the Claude Code executable"));

    let mut timeline = schema.timeline();
    assert!(timeline.chats().unwrap().is_empty());
    timeline.bind("claude-chat", &json!({
        "provider": "claude-code", "model": "sonnet", "workspace": tmp.path(), "connection": "other"
    })).unwrap();
    let sequence = timeline.start("claude-chat", "turn", "List files").unwrap();
    drop(timeline);
    let (id, kind, body) = reply(
        "reply",
        "",
        json!(null),
        json!({"call_id":"list","name":"list","namespace":"workspace",
            "input":{"kind":"function","arguments":"{\"path\":\".\"}"}}),
    );
    schema.seed("claude-chat", &[(&id, kind, body)]);
    let resumed = without_claude(&["resume", "claude-chat"]);
    assert!(!resumed.status.success());
    assert!(
        String::from_utf8_lossy(&resumed.stderr).contains("install the Claude Code executable")
    );
    assert!(
        schema
            .timeline()
            .records("claude-chat", sequence + 1, 10)
            .unwrap()
            .is_empty()
    );
}
