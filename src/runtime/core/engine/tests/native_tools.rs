//! Tools offered the way a provider's own harness offers them: by their own
//! names, outside any namespace, and free-form tools whose input is the
//! model's text.

mod support;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{Map, Value, json};
use support::{Overlap, Script, Step, TestHost, lock};
use syzygy_runtime_contracts::model::{
    ModelItem, ModelReply, Support, Tool, ToolCall, ToolInput, validate_tools,
};
use syzygy_runtime_engine::{
    Engine, Operation, Settings, ToolContext, ToolOutcome, ToolSet, ToolSpec, TurnOutcome, Turned,
};
use syzygy_runtime_storage::MemoryLog;

const GRAMMAR: &str = "start: \"*** Begin Patch\" /(.|\\n)*/";

type Seen = Arc<Mutex<Vec<String>>>;

fn native_tools(seen: &Seen) -> ToolSet {
    let mut tools = ToolSet::top_level();
    let read = ToolSpec {
        name: "Read".into(),
        description: "Read a file.".into(),
        parameters: json!({
            "type": "object",
            "properties": {"file_path": {"type": "string"}},
            "required": ["file_path"],
        }),
        operation: Operation::Read,
        strict: false,
    };
    tools
        .add(read, |_: &ToolContext, arguments: &Map<String, Value>| {
            Ok(ToolOutcome::ok(format!("read {}", arguments["file_path"])))
        })
        .unwrap();
    let seen = Arc::clone(seen);
    tools
        .add_freeform(
            "apply_patch",
            "Edit files with a patch.",
            Some(json!({"type": "grammar", "syntax": "lark", "definition": GRAMMAR})),
            Operation::Write,
            move |_: &ToolContext, arguments: &Map<String, Value>| {
                let input = arguments["input"].as_str().unwrap().to_owned();
                lock(&seen).push(input);
                Ok(ToolOutcome::ok("Done!"))
            },
        )
        .unwrap();
    tools
}

fn engine(tools: ToolSet) -> (Engine, Arc<Script>) {
    let script = Arc::new(Script::with_capabilities(Support {
        freeform_tools: true,
        ..Support::default()
    }));
    let host = TestHost {
        script: Arc::clone(&script),
        tools: Arc::new(tools),
        overlap: Arc::new(Overlap::default()),
        outputs: Default::default(),
        catalog: Default::default(),
    };
    let settings = Settings {
        poll: Duration::ZERO,
        flush: Duration::ZERO,
        ..Settings::default()
    };
    let engine = Engine::new(
        Arc::new(MemoryLog::default()),
        "tests",
        Arc::new(host),
        settings,
    )
    .unwrap();
    (engine, script)
}

fn call(id: &str, name: &str, input: ToolInput) -> ToolCall {
    ToolCall {
        assignment: None,
        call_id: id.into(),
        namespace: None,
        name: name.into(),
        input,
    }
}

fn completed(id: &str, text: &str, calls: Vec<ToolCall>) -> Vec<Step> {
    vec![Step::Complete(ModelReply {
        id: id.into(),
        text: text.into(),
        calls,
        replay: json!({"provider": "script", "model": "scripted", "connection": "test-connection", "native": id}),
        usage: None,
    })]
}

fn turn(engine: &Engine, conversation: &str) -> TurnOutcome {
    match engine.turn(conversation).unwrap() {
        Turned::Ran(outcome) => outcome,
        Turned::Busy => panic!("the conversation was busy"),
    }
}

/// A top-level set is offered as one unnamed namespace that holds a
/// function tool and a free-form tool with its grammar.
#[test]
fn a_top_level_set_offers_its_tools_by_their_own_names() {
    let advertised = native_tools(&Seen::default()).advertised();
    assert_eq!(advertised.len(), 1);
    assert!(advertised[0].top_level());
    assert!(validate_tools(&advertised).is_ok());
    let tools: Vec<Value> = advertised[0].tools.iter().map(|tool| json!(tool)).collect();
    assert_eq!(tools[0]["type"], "function");
    assert_eq!(tools[0]["name"], "Read");
    assert_eq!(
        tools[1],
        json!({
            "type": "custom",
            "name": "apply_patch",
            "description": "Edit files with a patch.",
            "format": {"type": "grammar", "syntax": "lark", "definition": GRAMMAR},
        })
    );
    assert!(matches!(advertised[0].tools[1], Tool::Custom { .. }));
}

/// A free-form call's text reaches the handler as `input`, whether the
/// model wrote it free-form or, offered the tool as a function, as the one
/// string argument; replay keeps each call's kind.
#[test]
fn a_free_form_call_reaches_its_tool_as_text() {
    let seen = Seen::default();
    let (engine, script) = engine(native_tools(&seen));
    assert!(
        engine
            .create_chat("chat", Default::default(), Map::new())
            .unwrap()
    );
    let patch = "*** Begin Patch\n*** Add File: a.txt\n+{\"not\": \"json\"}\n*** End Patch";
    script.then(completed(
        "r1",
        "",
        vec![
            call(
                "c1",
                "apply_patch",
                ToolInput::Custom {
                    input: patch.into(),
                },
            ),
            call(
                "c2",
                "apply_patch",
                ToolInput::Function {
                    arguments: json!({"input": "*** Begin Patch\n*** End Patch"}).to_string(),
                },
            ),
            call(
                "c3",
                "Read",
                ToolInput::Function {
                    arguments: r#"{"file_path":"a.txt"}"#.into(),
                },
            ),
        ],
    ));
    script.then(completed("r2", "Patched.", Vec::new()));
    engine
        .send("chat", "input-1", "Patch it", Value::Null)
        .unwrap();
    let outcome = turn(&engine, "chat");
    assert_eq!((outcome.requests, outcome.calls), (2, 3));
    assert_eq!(
        *lock(&seen),
        [
            patch.to_owned(),
            "*** Begin Patch\n*** End Patch".to_owned()
        ]
    );

    let second = &script.requests()[1];
    let ModelItem::Assistant { reply, results } = &second[1] else {
        panic!("the calls were not grouped: {second:?}");
    };
    assert_eq!(reply.calls[0].namespace, None);
    assert_eq!(
        reply.calls[0].input,
        ToolInput::Custom {
            input: patch.into()
        }
    );
    assert!(matches!(reply.calls[1].input, ToolInput::Function { .. }));
    assert!(results.iter().all(|result| !result.output.error));
    // The host renders a result; the default shows it as canonical JSON.
    assert!(
        results[2]
            .output
            .to_text()
            .contains(r#""text":"read \"a.txt\"""#)
    );
}
