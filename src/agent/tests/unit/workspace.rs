use super::*;
use runtime::{
    contracts::model::{
        Capabilities, Frame, FrameStream, ModelItem, ModelReply, Provider, ProviderError,
        RequestOptions, ToolCall, ToolInput,
    },
    engine::{
        Conversation, Engine, Host, HostError, Model, Settings, StoredEffect, Turned, Window, kinds,
    },
    storage::{MemoryLog, Metadata},
};
use std::sync::Mutex;
use tempfile::tempdir;

/// A model that asks for one call, then answers.
struct Once(Mutex<Option<ToolCall>>);

impl Provider for Once {
    fn connection(&self) -> &str {
        "test"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    fn stream(&self, _: &[ModelItem], _: &RequestOptions) -> Result<FrameStream, ProviderError> {
        let reply = match self.0.lock().unwrap().take() {
            Some(call) => ModelReply {
                id: "asked".into(),
                text: String::new(),
                calls: vec![call],
                replay: Value::Null,
                usage: None,
            },
            None => ModelReply {
                id: "answered".into(),
                text: "Done.".into(),
                calls: Vec::new(),
                replay: Value::Null,
                usage: None,
            },
        };
        Ok(Box::new(std::iter::once(Ok(Frame::Completed(reply)))))
    }
}

struct Agent {
    model: Arc<Once>,
    tools: Arc<ToolSet>,
}

impl Host for Agent {
    fn model(&self, _: &Conversation) -> Result<Model, HostError> {
        Ok(Model {
            provider: self.model.clone(),
            profile: "test".into(),
            options: RequestOptions::default(),
        })
    }

    fn tools(&self, _: &Conversation) -> Result<Arc<ToolSet>, HostError> {
        Ok(Arc::clone(&self.tools))
    }
}

/// Run one call through the engine, as the app does, and return what the
/// tool reported: its JSON output, or its error.
fn invoke(
    root: &Path,
    name: &str,
    arguments: Value,
    approve: impl FnMut(Approval<'_>) -> io::Result<bool> + Send + 'static,
) -> Value {
    run(root, name, arguments, approve).0
}

/// Run one call through the engine, as the app does, and return what the
/// tool reported and the effects the log keeps beside the call.
fn run(
    root: &Path,
    name: &str,
    arguments: Value,
    approve: impl FnMut(Approval<'_>) -> io::Result<bool> + Send + 'static,
) -> (Value, Vec<ToolEffect>) {
    let approve = Mutex::new(approve);
    let tools = tools(root.to_owned(), move |action: Approval<'_>| {
        let mut approve = approve.lock().unwrap();
        approve(action)
    });
    let call = ToolCall {
        call_id: "call".into(),
        namespace: Some(NAMESPACE.into()),
        name: name.to_owned(),
        input: ToolInput::Function {
            arguments: arguments.to_string(),
        },
    };
    let host = Agent {
        model: Arc::new(Once(Mutex::new(Some(call)))),
        tools: Arc::new(tools),
    };
    let log = Arc::new(MemoryLog::default());
    let engine = Engine::new(log, "tests", Arc::new(host), Settings::default()).unwrap();
    engine
        .create_chat("chat", Metadata::new(), Map::new())
        .unwrap();
    engine.send("chat", "input", "Go", Value::Null).unwrap();
    assert!(matches!(engine.turn("chat").unwrap(), Turned::Ran(_)));
    let messages = engine.messages("chat", Window::default()).unwrap();
    let result = messages
        .iter()
        .find(|message| message.id() == "result:call")
        .expect("the call has a result");
    let content = result.message.content();
    let fields = content.result().unwrap();
    let reported = if fields["ok"] == true {
        let text = fields
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or(content.text());
        serde_json::from_str(text).unwrap()
    } else {
        json!({"error": fields["failure"]["message"], "certainty": fields["failure"]["certainty"]})
    };
    let window = Window {
        kinds: &[kinds::EFFECT],
        ..Window::default()
    };
    let effects = engine
        .entries("chat", window)
        .unwrap()
        .iter()
        .map(|entry| {
            let stored = StoredEffect::read(entry).unwrap();
            assert_eq!(
                (stored.call_id.as_str(), stored.tool.as_str()),
                ("call", name)
            );
            stored.effect
        })
        .collect();
    (reported, effects)
}

#[test]
fn edit_requires_approval_respects_changed_input_and_paginates_reads() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let file = root.join("hello.rs");
    let create = json!({"path":"hello.rs","before":"","after":"first\nsecond\n"});
    assert_eq!(
        invoke(&root, "edit", create.clone(), |_| Ok(false))["denied"],
        true
    );
    assert!(!file.exists());
    let expected = file.clone();
    assert_eq!(
        invoke(&root, "edit", create.clone(), move |action| {
            let Approval::Edit {
                path,
                before,
                after,
            } = action
            else {
                panic!("expected an edit");
            };
            assert_eq!(path, expected);
            assert_eq!(before, "");
            assert_eq!(after, "first\nsecond\n");
            Ok(true)
        })["written"],
        13
    );
    assert!(
        invoke(&root, "edit", create, |_| panic!(
            "cannot clobber an existing file"
        ))["error"]
            .is_string()
    );
    let read = json!({"path":"hello.rs","start_line":2});
    assert_eq!(
        invoke(&root, "read", read, |_| panic!("reading should not prompt"))["lines"],
        json!(["second"])
    );
    let edit = json!({"path":"hello.rs","before":"first","after":"changed"});
    let changed = file.clone();
    assert!(
        invoke(&root, "edit", edit.clone(), move |_| {
            fs::write(&changed, "concurrently changed")?;
            Ok(true)
        })["error"]
            .as_str()
            .unwrap()
            .contains("changed since preview")
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "concurrently changed");
    fs::write(&file, "first").unwrap();
    assert_eq!(invoke(&root, "edit", edit, |_| Ok(true))["written"], 7);
}

#[test]
fn paths_and_read_budget_remain_scoped_to_the_workspace() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("ws");
    fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    fs::write(tmp.path().join("outside"), "private").unwrap();
    for bad in [
        "../outside".to_owned(),
        tmp.path().join("outside").display().to_string(),
    ] {
        let result = invoke(&root, "read", json!({"path":bad,"start_line":1}), |_| {
            Ok(true)
        });
        assert!(result["error"].is_string());
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(tmp.path(), root.join("linked")).unwrap();
        let result = invoke(
            &root,
            "read",
            json!({"path":"linked/outside","start_line":1}),
            |_| Ok(true),
        );
        assert!(
            result["error"]
                .as_str()
                .unwrap()
                .contains("leaves workspace")
        );
        let result = invoke(
            &root,
            "edit",
            json!({"path":"linked/new","before":"","after":"oops"}),
            |_| panic!("invalid before approval"),
        );
        assert!(result["error"].is_string());
    }
    fs::write(root.join("line"), "x".repeat(OUTPUT_LIMIT)).unwrap();
    let too_long = invoke(&root, "read", json!({"path":"line","start_line":1}), |_| {
        Ok(true)
    });
    assert!(too_long["error"].is_string());
    fs::write(root.join("line"), "x\n".repeat(201)).unwrap();
    let page = invoke(&root, "read", json!({"path":"line","start_line":1}), |_| {
        Ok(true)
    });
    assert_eq!(page["next_line"], 201);
    assert_eq!(page["lines"].as_array().unwrap().len(), 200);
}

#[test]
fn executable_and_arguments_require_approval_and_record_exit_status() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let command = json!({"program":"rustc","args":["--version"]});
    let expected = root.clone();
    let denied = invoke(&root, "command", command.clone(), move |action| {
        let Approval::Command {
            directory,
            program,
            args,
        } = action
        else {
            panic!("expected a command");
        };
        assert_eq!(directory, expected);
        assert_eq!(program, "rustc");
        assert_eq!(args, &["--version"]);
        Ok(false)
    });
    assert_eq!(denied["denied"], true);
    let executed = invoke(&root, "command", command, |_| Ok(true));
    assert_eq!(executed["exit_code"], 0, "{executed}");
    assert!(executed["stdout"].as_str().unwrap().contains("rustc"));
    let missing = invoke(
        &root,
        "command",
        json!({"program":"nonexistent-syzygy-test-executable","args":[]}),
        |_| Ok(true),
    );
    assert!(missing["error"].is_string());
    assert_eq!(missing["certainty"], "observed_failure");
}

#[test]
fn edits_record_the_file_they_changed_with_its_diff() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let create = json!({"path":"notes.md","before":"","after":"first\nsecond\n"});
    let (denied, effects) = run(&root, "edit", create.clone(), |_| Ok(false));
    assert_eq!(
        (denied["denied"].clone(), effects),
        (json!(true), Vec::new())
    );
    let (_, effects) = run(&root, "edit", create, |_| Ok(true));
    assert_eq!(
        effects,
        [ToolEffect::FileChange(FileChange {
            path: "notes.md".into(),
            kind: ChangeKind::Added,
            diff: "--- /dev/null\n+++ b/notes.md\n@@ -0,0 +1,2 @@\n+first\n+second\n".into(),
        })]
    );
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src").join("lib.rs"), "a\nb\nc\n").unwrap();
    let change = json!({"path":"./src/lib.rs","before":"b","after":"B"});
    let (written, effects) = run(&root, "edit", change, |_| Ok(true));
    assert_eq!(written, json!({"written": 6}));
    assert_eq!(
        effects,
        [ToolEffect::FileChange(FileChange {
            path: "src/lib.rs".into(),
            kind: ChangeKind::Modified,
            diff: "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n".into(),
        })],
        "the change names the file relative to the workspace"
    );
    let same = json!({"path":"src/lib.rs","before":"B","after":"B"});
    let (written, effects) = run(&root, "edit", same, |_| Ok(true));
    assert_eq!(
        (written["written"].clone(), effects),
        (json!(6), Vec::new())
    );
}

#[test]
fn commands_record_what_ran_with_its_exit_code_and_output() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let version = json!({"program":"rustc","args":["--version"]});
    let (denied, effects) = run(&root, "command", version.clone(), |_| Ok(false));
    assert_eq!(
        (denied["denied"].clone(), effects),
        (json!(true), Vec::new())
    );
    let (executed, effects) = run(&root, "command", version, |_| Ok(true));
    let [ToolEffect::Command(ran)] = effects.as_slice() else {
        panic!("one command ran: {effects:?}");
    };
    assert_eq!(ran.command, ["rustc", "--version"]);
    assert_eq!(ran.exit_code, Some(0));
    assert!(ran.stdout.contains("rustc") && !ran.truncated);
    assert_eq!(
        executed,
        json!({"exit_code":ran.exit_code,"stdout":ran.stdout,"stderr":ran.stderr,"truncated":false}),
        "the model reads what the effect records"
    );
    let failing = json!({"program":"rustc","args":["--no-such-flag"]});
    let (executed, effects) = run(&root, "command", failing, |_| Ok(true));
    let [ToolEffect::Command(ran)] = effects.as_slice() else {
        panic!("one command ran: {effects:?}");
    };
    assert_eq!(executed["exit_code"], 1);
    assert_eq!(ran.exit_code, Some(1));
    assert!(!ran.stderr.is_empty());
    let missing = json!({"program":"nonexistent-syzygy-test-executable","args":[]});
    let (_, effects) = run(&root, "command", missing, |_| Ok(true));
    assert!(effects.is_empty(), "nothing ran");
}

#[test]
fn a_stopped_command_fails_uncertain_and_still_records_what_ran() {
    let ran = CommandRun {
        command: vec!["sleep".into(), "999".into()],
        exit_code: None,
        stdout: "partial".into(),
        stderr: String::new(),
        truncated: false,
    };
    let limit = io::Error::new(io::ErrorKind::TimedOut, "command interrupted");
    let stopped = outcome(Err(Failure::Stopped(
        limit,
        ToolEffect::Command(ran.clone()),
    )));
    assert!(!stopped.ok);
    assert_eq!(
        stopped.failure.unwrap().certainty,
        Some(Certainty::UnknownOutcome)
    );
    assert_eq!(stopped.tool_effects, [ToolEffect::Command(ran)]);
}

#[test]
fn calls_that_break_a_tool_schema_are_refused_with_the_reason() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let refused = |name: &str, arguments: Value| {
        let refused = invoke(&root, name, arguments, |_| {
            panic!("a refused call never asks")
        });
        assert_eq!(refused["certainty"], "not_started");
        refused["error"].clone()
    };
    assert_eq!(
        refused("read", json!({"path": "notes.md"})),
        "invalid arguments: start_line: required property is missing"
    );
    assert_eq!(
        refused("read", json!({"path": "notes.md", "start_line": 0})),
        "invalid arguments: start_line: constraint minimum requires 1; received 0"
    );
    assert_eq!(
        refused(
            "command",
            json!({"program": "ls", "args": "-la", "shell": true})
        ),
        "invalid arguments: shell: additional property is not allowed; args: expected array; received string"
    );
    assert_eq!(refused("erase", json!({})), "unknown tool: erase");
}

#[test]
fn the_tools_are_offered_in_one_namespace_with_closed_schemas() {
    let advertised = advertised();
    assert_eq!(advertised.len(), 1);
    assert_eq!(advertised[0].name, NAMESPACE);
    let names: Vec<_> = advertised[0]
        .tools
        .iter()
        .map(|tool| match tool {
            runtime::contracts::model::Tool::Function(function) => {
                assert_eq!(function.parameters["additionalProperties"], false);
                function.name.as_str()
            }
            other => panic!("unexpected tool {other:?}"),
        })
        .collect();
    assert_eq!(names, ["list", "read", "edit", "command"]);
}
