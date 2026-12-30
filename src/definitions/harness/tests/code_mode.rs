//! Codex's code mode: what `exec` and `wait` tell the model, compared with
//! the pinned source and a labelled capture, and how scripts behave.

mod support;

use std::{
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    thread::sleep,
    time::{Duration, Instant},
};

use base64::Engine as _;
use regex::Regex;
use runtime::workspace::Workspace;
use runtime::{
    contracts::model::Part,
    engine::{
        Operation, Pending, ToolContext, ToolFailure, ToolOutcome, ToolSet, ToolSpec,
        configuration::{Declaration, PermissionMode, RegisteredTool},
    },
};
use serde_json::{Map, Value, json};
use support::context;
use syzygy_harness::codex::{self, Setup};
use syzygy_local_tools::{
    Approval,
    process::{Interpreter, LocalShell},
};
use tempfile::{TempDir, tempdir};

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

fn pinned() -> Value {
    serde_json::from_str(include_str!("fixtures/codex-rust-v0.179.0/code-mode.json")).unwrap()
}

/// What that release sent for gpt-6.3-astra.
fn captured() -> Value {
    serde_json::from_str(include_str!(
        "fixtures/codex-rust-v0.179.0/code-mode-calls.json"
    ))
    .unwrap()
}

fn spec(name: &str, parameters: Value) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: format!("The {name} tool."),
        parameters,
        operation: Operation::Read,
        strict: false,
    }
}

/// `exec` and `wait` over Codex's own tools in a temporary workspace, and a
/// few tools of an application's.
struct Session {
    dir: TempDir,
    tools: Vec<RegisteredTool>,
    context: ToolContext,
    ticks: Arc<AtomicU32>,
}

impl Session {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        let mut tools = codex::nested_tools(Setup {
            workspace: Workspace::new(dir.path()).unwrap(),
            shell: Interpreter::user(),
            processes: Arc::new(LocalShell::default()),
            permissions: PermissionMode::Autonomous,
            approve: Arc::new(|_: Approval<'_>| Ok(true)),
            custom_tools: true,
        })
        .unwrap();
        let number =
            json!({"type": "object", "properties": {"n": {"type": "integer"}}, "required": ["n"]});
        tools
            .add(
                spec("answer", number),
                |_: &ToolContext, arguments: &Map<String, Value>| {
                    Ok(ToolOutcome::ok(arguments["n"].to_string()))
                },
            )
            .unwrap();
        let ticks = Arc::new(AtomicU32::new(0));
        let count = Arc::clone(&ticks);
        let empty = json!({"type": "object", "properties": {}});
        tools
            .add(
                spec("tick-tock", empty.clone()),
                move |_: &ToolContext, _: &Map<String, Value>| {
                    count.fetch_add(1, Ordering::Relaxed);
                    Ok(ToolOutcome::ok(""))
                },
            )
            .unwrap();
        tools
            .add(
                spec("refuse", empty.clone()),
                |_: &ToolContext, _: &Map<String, Value>| {
                    Ok(ToolOutcome::failed(ToolFailure::new("no", "not today")))
                },
            )
            .unwrap();
        tools
            .add(
                spec("picture", empty.clone()),
                |_: &ToolContext, _: &Map<String, Value>| {
                    Ok(ToolOutcome::ok("a dot").with_part(Part::Image {
                        media_type: "image/png".into(),
                        data: PNG.into(),
                    }))
                },
            )
            .unwrap();
        tools
            .add(
                spec("ask", empty),
                |_: &ToolContext, _: &Map<String, Value>| {
                    Ok(ToolOutcome::pending(
                        "asked",
                        Pending::new("q1", "question"),
                    ))
                },
            )
            .unwrap();
        let declarations: Vec<_> = tools.registered().map(|tool| tool.declaration).collect();
        let registries = support::registries(dir.path());
        let tools = registries
            .harnesses
            .get("codex")
            .unwrap()
            .package(
                &"code-mode/gpt-6.3-astra".into(),
                &declarations,
                Arc::new(tools),
            )
            .unwrap();
        Self {
            dir,
            tools,
            context: context(),
            ticks,
        }
    }

    /// The same tools for a conversation no other test uses.
    fn named(conversation: &str) -> Self {
        let mut session = Self::new();
        session
            .context
            .engine
            .create_chat(conversation, Default::default(), Map::new())
            .unwrap();
        session.context.conversation = conversation.into();
        session
    }

    fn exec(&self, source: &str) -> ToolOutcome {
        let arguments = json!({"input": source});
        self.tools[0]
            .handler
            .call(&self.context, arguments.as_object().unwrap())
            .unwrap()
    }

    fn wait(&self, arguments: Value) -> ToolOutcome {
        self.tools[1]
            .handler
            .call(&self.context, arguments.as_object().unwrap())
            .unwrap()
    }
}

/// The text under the header, which must say `status`.
fn output(outcome: &ToolOutcome, status: &str) -> String {
    let (head, rest) = outcome.text.split_once("\nWall time ").unwrap();
    assert_eq!(head, status, "{}", outcome.text);
    assert_eq!(rest.split_once(" seconds\nOutput:\n").unwrap().1, "");
    outcome
        .parts
        .iter()
        .take_while(|p| matches!(p, Part::Text { .. }))
        .map(Part::to_text)
        .collect::<Vec<_>>()
        .join("\n")
}

fn completed(outcome: &ToolOutcome) -> String {
    assert!(outcome.ok, "{outcome:?}");
    output(outcome, "Script completed")
}

fn failed(outcome: &ToolOutcome) -> String {
    assert!(!outcome.ok, "{outcome:?}");
    // Hosts show a failure's message alone, so it is the whole text.
    assert_eq!(outcome.failure.as_ref().unwrap().message, outcome.text);
    output(outcome, "Script failed")
}

fn cell(outcome: &ToolOutcome) -> String {
    assert!(outcome.ok, "{outcome:?}");
    let line = outcome.text.lines().next().unwrap();
    line.strip_prefix("Script running with cell ID ")
        .unwrap_or_else(|| panic!("{}", outcome.text))
        .into()
}

fn description(tool: &RegisteredTool) -> &str {
    match &tool.declaration {
        Declaration::Function { description, .. } | Declaration::Freeform { description, .. } => {
            description
        }
        Declaration::ProviderTyped { .. } => panic!("not provider typed"),
    }
}

/// The section `exec`'s description has for `heading`.
fn section<'a>(description: &'a str, heading: &str) -> &'a str {
    let start = description.find(&format!("### {heading}\n")).unwrap();
    let rest = &description[start..];
    rest.find("\n\n### ").map_or(rest, |end| &rest[..end])
}

/// `exec`'s description is the pinned source's text, but for the helpers
/// and tools that have no counterpart here and the engine's name.
#[test]
fn exec_reads_as_the_pinned_source_composes_it() {
    let session = Session::new();
    let pinned = pinned();
    let text = |name: &str| pinned[name].as_str().unwrap().to_owned();
    let intro = text("EXEC_DESCRIPTION_INTRO");
    assert_eq!(intro.matches("a fresh V8 isolate").count(), 1);
    let left_out = ["- `audio(", "- `generatedImage("];
    let helpers = text("EXEC_HELPERS_TEMPLATE");
    let kept: Vec<&str> = helpers
        .lines()
        .filter(|line| !left_out.iter().any(|name| line.starts_with(name)))
        .collect();
    assert_eq!(kept.len() + left_out.len(), helpers.lines().count());
    let expected = [
        [
            intro.replace("a fresh V8 isolate", "a fresh QuickJS isolate"),
            text("LEGACY_NESTED_TOOL_TYPES"),
            text("EXEC_DESCRIPTION_BODY_TEMPLATE")
                .replace("{{ default_exec_yield_time_ms }}", "30000"),
        ]
        .join("\n"),
        [
            kept.join("\n").replace(
                "immediately injects an extra `custom_tool_call_output` for the current `exec` call.",
                "immediately sends progress to the host and includes the value in the cell output."
            ).replace(
                "{{ image_helper }}",
                &text("UNIFIED_IMAGE_HELPER_DESCRIPTION"),
            ),
            text("LEGACY_ALL_TOOLS"),
            text("EXEC_YIELD_CONTROL_GUIDANCE"),
        ]
        .join("\n"),
        format!(
            "Shared MCP Types:\n```ts\n{}\n```",
            text("MCP_TYPESCRIPT_PREAMBLE")
        ),
    ]
    .join("\n\n");
    let ours = description(&session.tools[0]);
    let (fixed, tools) = ours.split_at(ours.find("\n\n### `").unwrap());
    assert_eq!(fixed, expected);
    // Nothing is deferred here, so nothing says so.
    assert!(!ours.contains(&text("DEFERRED_NESTED_TOOLS_GUIDANCE")));
    let headings: Vec<&str> = tools
        .lines()
        .filter_map(|line| line.strip_prefix("### "))
        .collect();
    assert_eq!(
        headings,
        [
            "`answer`",
            "`apply_patch`",
            "`ask`",
            "`exec_command`",
            "`picture`",
            "`refuse`",
            "`tick_tock` (`tick-tock`)",
            "`view_image`",
            "`write_stdin`",
        ]
    );
}

#[test]
fn wait_and_the_grammar_are_the_captured_ones() {
    let session = Session::new();
    let captured = captured();
    let Declaration::Function {
        name,
        description,
        schema,
        strict,
    } = &session.tools[1].declaration
    else {
        panic!("wait is a function");
    };
    assert_eq!(name, "wait");
    assert_eq!(
        json!({"description": description, "strict": strict, "parameters": schema}),
        captured["wait"]
    );
    let expected = format!(
        "Waits on a yielded `exec` cell and returns new output or completion.\n{}",
        pinned()["WAIT_DESCRIPTION_TEMPLATE"].as_str().unwrap()
    );
    assert_eq!(description, &expected);
    let Declaration::Freeform { name, grammar, .. } = &session.tools[0].declaration else {
        panic!("exec is freeform");
    };
    assert_eq!(name, "exec");
    assert_eq!(grammar.as_ref(), Some(&captured["exec_format"]));
}

#[test]
fn codexs_tools_are_declared_as_codex_declares_them() {
    let session = Session::new();
    let ours = description(&session.tools[0]);
    let captured = captured();
    for name in ["apply_patch", "exec_command", "view_image", "write_stdin"] {
        if name == "exec_command" && !cfg!(windows) {
            // The Windows guidance and yield range are Windows'.
            continue;
        }
        let own = section(ours, &format!("`{name}`"));
        assert_eq!(own, captured["declarations"][name], "{name}");
    }
}

/// The cases of Codex's own renderer tests (`description.rs`,
/// `json_schema_types_tests.rs`) that apply to its default composition.
#[test]
fn schemas_read_as_codexs_typescript() {
    let registries = support::registries(tempdir().unwrap().path());
    let codex = registries.harnesses.get("codex").unwrap();
    let render = |schema: Value| {
        let declaration = Declaration::Function {
            name: "tool".into(),
            description: "Tool".into(),
            schema,
            strict: false,
        };
        let tools = codex
            .package(
                &"code-mode".into(),
                &[declaration],
                Arc::new(ToolSet::top_level()),
            )
            .unwrap();
        let text = section(description(&tools[0]), "`tool`");
        let text = text
            .strip_prefix(
                "### `tool`\nTool\n\nexec tool declaration:\n```ts\ndeclare const tools: { tool(args: ",
            )
            .unwrap();
        text.strip_suffix("): Promise<unknown>; };\n```")
            .unwrap()
            .to_owned()
    };
    for (schema, expected) in [
        (
            json!({"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"], "additionalProperties": false}),
            "{ city: string; }",
        ),
        (
            json!({"type": "object", "properties": {}, "additionalProperties": false}),
            "{}",
        ),
        (json!({"type": "object"}), "{ [key: string]: unknown; }"),
        (json!(true), "unknown"),
        (json!(false), "never"),
        (
            json!({"type": "object", "properties": {"weather": {
                "type": "array",
                "description": "look up weather for a given list of locations",
                "items": {"type": "object", "properties": {"location": {"type": "string"}}, "required": ["location"]}
            }}, "required": ["weather"]}),
            "{\n  // look up weather for a given list of locations\n  weather: Array<{ location: string; }>;\n}",
        ),
        (
            json!({"$ref": "#/$defs/Label", "enum": ["A"], "$defs": {"Label": {"type": "string"}}}),
            r#"(string) & ("A")"#,
        ),
        (
            json!({"$ref": "#/$defs/Foo%20Bar", "$defs": {"Foo Bar": {"type": "string"}}}),
            "string",
        ),
        (
            json!({
                "allOf": [
                    {"$ref": "#/$defs/Choice"},
                    {"type": "object", "properties": {"value": {"type": "string"}}}
                ],
                "$defs": {"Choice": {"oneOf": [{"type": "string"}, {"type": "number"}]}}
            }),
            "(string | number) & { value?: string; }",
        ),
        (
            json!({"type": "string", "allOf": [{"enum": ["a | b"]}, {"enum": ["a | b", "x"]}]}),
            r#"("a | b") & ("a | b" | "x")"#,
        ),
        (
            json!({
                "type": "object",
                "required": ["name"],
                "properties": {"name": {"type": "string"}, "emails": {"type": "array", "items": {"type": "string"}}},
                "anyOf": [
                    {"properties": {"emails": {"type": "array"}}, "required": ["emails"]},
                    {"properties": {"phone": {"type": "string"}}, "required": ["phone"]}
                ]
            }),
            "{ emails: unknown[]; } | { phone: string; }",
        ),
        (
            json!({
                "$defs": {"Choice": {"type": "string"}},
                "type": "object",
                "properties": {"nested": {
                    "$id": "urn:nested",
                    "$defs": {"Choice": {"type": "number"}},
                    "type": "object",
                    "properties": {"value": {"$ref": "#/$defs/Choice"}}
                }}
            }),
            "{ nested?: { value?: unknown; }; }",
        ),
        (
            json!({"type": "object", "properties": {"value": {"type": "string", "description": "x".repeat(16_000)}}}),
            "unknown",
        ),
        (json!({"const": "x".repeat(64_000)}), "unknown"),
    ] {
        assert_eq!(render(schema.clone()), expected, "{schema}");
    }

    // A recursive schema shows one level inside itself, then `unknown`.
    let recursive = render(json!({
        "type": "object",
        "properties": {"clauses": {"type": "array", "items": {"$ref": "#/$defs/Boolean~1Clause~0v1"}}},
        "$defs": {
            "Boolean/Clause~v1": {"type": "object", "properties": {"query": {"$ref": "#/$defs/Query"}}},
            "Query": {"oneOf": [
                {"type": "string"},
                {"type": "object", "properties": {"clauses": {"type": "array", "items": {"$ref": "#/$defs/Boolean~1Clause~0v1"}}}}
            ]}
        }
    }));
    assert!(recursive.contains("clauses?: Array<{ query?: string | { clauses?: Array<{"));
    assert!(recursive.contains("query?: string | { clauses?: Array<unknown>; };"));

    // A schema expands 32 references, and one to nothing costs none.
    let properties = |count: usize, target: &str| -> Map<String, Value> {
        (0..count)
            .map(|index| (format!("p{index}"), json!({"$ref": target})))
            .collect()
    };
    let item = json!({"Item": {"type": "string"}});
    let many = render(
        json!({"type": "object", "properties": properties(34, "#/$defs/Item"), "$defs": item}),
    );
    assert_eq!(many.matches("string").count(), 32);
    assert_eq!(many.matches("unknown").count(), 2);
    let mut dangling = properties(32, "#/$defs/Missing");
    dangling.insert("valid".into(), json!({"$ref": "#/$defs/Item"}));
    let dangling = render(json!({"type": "object", "properties": dangling, "$defs": item}));
    assert!(dangling.contains("valid?: string;"));
}

/// The scripted calls answer as the older Codex answered them.
#[test]
fn scripts_answer_as_codex_answered() {
    let session = Session::named("replay");
    let png = base64::engine::general_purpose::STANDARD
        .decode(PNG)
        .unwrap();
    fs::write(session.dir.path().join("pic.png"), png).unwrap();
    let wall = Regex::new(r"Wall time \d+\.\d seconds").unwrap();
    let id = Regex::new(r"cell ID \w+").unwrap();
    let steady = |text: &str| {
        let text = wall.replace(text, "Wall time <wall> seconds");
        id.replace(&text, "cell ID <id>").replace("\r\n", "\n")
    };
    let mut running = String::new();
    let captured = captured();
    for call in captured["calls"].as_array().unwrap() {
        let input = &call["input"];
        let result = if call["tool"] == "exec" {
            // Codex waits on a promise that nothing settles; here that fails
            // at once, so a timeout stands in for it.
            let source = input.as_str().unwrap().replace(
                "new Promise(() => {})",
                "new Promise(r => setTimeout(r, 60000))",
            );
            let arguments = json!({"input": source});
            session.tools[0]
                .handler
                .call(&session.context, arguments.as_object().unwrap())
        } else {
            let mut arguments = input.clone();
            if arguments["cell_id"] != "nope" {
                arguments["cell_id"] = json!(running);
            }
            Ok(session.wait(arguments))
        };
        let items: Vec<&str> = call["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item.as_str().unwrap())
            .collect();
        let outcome = match result {
            Ok(outcome) => outcome,
            // An input that is no script is refused with Codex's message.
            Err(error) => {
                assert_eq!([error.message.as_str()], items[..], "{input}");
                continue;
            }
        };
        if outcome.text.starts_with("Script running") {
            running = cell(&outcome);
        }
        // The first content item is the header, followed by one per emission.
        let mut ours = steady(&outcome.text);
        for (index, part) in outcome.parts.iter().enumerate() {
            if index > 0 {
                ours.push('\n');
            }
            ours.push_str(&match part {
                Part::Image { media_type, data } => format!("data:{media_type};base64,{data}"),
                part => part.to_text(),
            });
        }
        let ours = steady(&ours);
        let theirs = steady(&format!("{}{}", items[0], items[1..].join("\n")));
        match input.as_str().unwrap_or_default() {
            // Each engine and validator words these its own way.
            text if text.contains("cmd:5") => {
                assert!(ours.contains("Output:\nstring\n"), "{ours}");
            }
            text if text.contains("boom") => {
                let line = |text: &str| text.split("\n    at ").next().unwrap().to_owned();
                assert_eq!(line(&ours), line(&theirs));
                assert!(ours.contains("\n    at "), "{ours}");
            }
            "return 5" => {
                assert!(ours.contains("Script error:\nSyntaxError: "), "{ours}");
            }
            // The tools differ. The list and the layout are tested above.
            text if text.contains("ALL_TOOLS") => {
                assert!(
                    ours.contains(
                        r#"Output:
["answer","apply_patch","ask","exec_command","#
                    ),
                    "{ours}"
                );
                assert!(ours.contains(
                    "Promise<{\n  // Data URL for the loaded image.\n  image_url: string;\n}>; };"
                ));
            }
            _ => assert_eq!(ours, theirs, "{input}"),
        }
    }
    assert!(session.dir.path().join("added.txt").exists());
}

#[test]
fn nested_tools_return_what_their_declarations_say() {
    let session = Session::new();
    let answers = session.exec(
        "const both = await Promise.all([tools.answer({n: 6 * 7}), tools.answer({n: 1})]);
         text(both);
         text(await tools.picture());
         text(await tools.tick_tock() === '');
         for (const call of [() => tools.refuse(), () => tools.answer({n: 'x'}), () => tools.apply_patch({})]) {
           try { await call(); text('unreached') } catch (error) { text(typeof error + ': ' + error) }
         }
         try { await tools.unknown() } catch (error) { text(error instanceof TypeError) }",
    );
    let answer = completed(&answers);
    let lines: Vec<&str> = answer.lines().collect();
    assert_eq!(lines[0], r#"["42","1"]"#);
    assert_eq!(lines[1], "a dot");
    assert_eq!(lines[2], format!("data:image/png;base64,{PNG}"));
    assert_eq!(lines[3], "true");
    assert_eq!(lines[4], "string: not today");
    assert!(
        lines[5].starts_with("string: tool answer refused"),
        "{lines:?}"
    );
    assert_eq!(
        lines[6],
        "string: tool `apply_patch` expects a string input"
    );
    assert_eq!(lines[7], "true");

    // A tool's effects stay with the call that ran it.
    let patched = session.exec(
        r#"await tools.apply_patch("*** Begin Patch\n*** Add File: a.txt\n+one\n*** End Patch")"#,
    );
    assert_eq!(completed(&patched), "");
    assert_eq!(patched.effects.len(), 1);
}

/// A command still running at its yield gives a session a script can poll.
#[test]
fn a_command_returns_its_whole_output_and_exit_code() {
    let session = Session::new();
    let command = if cfg!(windows) {
        "Write-Output ('x' * 60000); exit 3"
    } else {
        "printf 'x%.0s' $(seq 60000); exit 3"
    };
    let run = session.exec(&format!(
        "const cmd = {};
         const whole = await tools.exec_command({{cmd}});
         text([whole.output.trim().length, whole.exit_code, 'session_id' in whole, whole.original_token_count >= 15000]);
         const cut = await tools.exec_command({{cmd, max_output_tokens: 10}});
         text(cut.output.startsWith('Warning: truncated output (original token count: '));
         text(typeof whole.wall_time_seconds + ' ' + /^[0-9a-f]{{6}}$/.test(whole.chunk_id));",
        json!(command)
    ));
    assert_eq!(completed(&run), "[60000,3,false,true]\ntrue\nnumber true");
    assert_eq!(run.effects.len(), 2);
}

#[test]
fn images_keep_their_place_among_the_text() {
    let session = Session::new();
    let shown = session.exec(&format!(
        "text('one'); image('data:image/png;base64,{PNG}');
         text('two'); image({{type: 'image', data: '{PNG}', mimeType: 'image/png'}}); text('');
         text('three')"
    ));
    assert_eq!(completed(&shown), "one");
    let image = Part::Image {
        media_type: "image/png".into(),
        data: PNG.into(),
    };
    let text = |text: &str| Part::Text { text: text.into() };
    assert_eq!(
        shown.parts,
        [
            text("one"),
            image.clone(),
            text("two"),
            image.clone(),
            text("three")
        ]
    );

    // Among images each text pays from the budget in turn.
    let cut = session.exec(&format!(
        "// @exec: {{\"max_output_tokens\": 3}}
         text('abcd'); image('data:image/png;base64,{PNG}'); text('e'.repeat(80)); text('gone')"
    ));
    assert_eq!(completed(&cut), "abcd");
    assert_eq!(
        cut.parts,
        [
            text("abcd"),
            image,
            text(&format!("{0}…18 tokens truncated…{0}", "e".repeat(4))),
            text("[omitted 1 text items ...]")
        ]
    );

    for (value, message) in [
        ("5", "image expects a non-empty image URL string"),
        ("''", "image expects a non-empty image URL string"),
        ("[]", "image expects a non-empty image URL string"),
        (
            "{type: 'text'}",
            "image only accepts MCP image blocks, got \"text\"",
        ),
        ("{type: 'image'}", "image expected MCP image data"),
        ("'pic.png'", "Tool call failed: invalid image output"),
        (
            "'HTTPS://example.invalid/a.png'",
            "Tool call failed: remote image URLs",
        ),
        // No model reads these bytes as an image.
        (
            "'data:image/png;base64,aGVsbG8='",
            "Tool call failed: invalid image output",
        ),
    ] {
        let outcome = session.exec(&format!("image({value})"));
        let failure = failed(&outcome);
        let error = failure.strip_prefix("Script error:\n").unwrap();
        assert!(error.starts_with(message), "{value}: {error}");
    }
}

#[test]
fn stored_values_last_for_their_conversation_alone() {
    let session = Session::named("stores");
    let kept = session.exec("store('list', [1, {a: null}]); throw new Error('after')");
    assert!(failed(&kept).starts_with("Script error:\nError: after\n"));
    let read = "text(load('list')); text(load('none'))";
    assert_eq!(
        completed(&session.exec(read)),
        "[1,{\"a\":null}]\nundefined"
    );
    let other = Session::named("stores-other");
    assert_eq!(completed(&other.exec(read)), "undefined\nundefined");
    assert_eq!(
        failed(&session.exec("store('f', () => 1)")),
        "Script error:\nUnable to store \"f\". Only plain serializable objects can be stored."
    );
    let large = session.exec("store('large', 'x'.repeat(3 * 1024 * 1024))");
    assert!(failed(&large).contains("limited to 2 MiB per session"));
    assert_eq!(completed(&session.exec("text(load('list')[0])")), "1");
}

#[test]
fn timeouts_run_in_order_and_do_not_hold_the_script() {
    let session = Session::new();
    let started = Instant::now();
    let run = session.exec(
        "setTimeout(() => text('never'), 60000);
         const cleared = setTimeout(() => text('cleared'), 1);
         clearTimeout(cleared); clearTimeout(); clearTimeout(999);
         setTimeout(() => text('second'), 40);
         setTimeout(() => text('first'), 20);
         await new Promise(done => setTimeout(done, 60));
         text(typeof cleared)",
    );
    assert_eq!(completed(&run), "first\nsecond\nnumber");
    assert!(started.elapsed() < Duration::from_secs(10));
    let thrown = session.exec(
        "setTimeout(() => { throw 'late' }, 1); await new Promise(done => setTimeout(done, 5000))",
    );
    assert_eq!(failed(&thrown), "Script error:\nlate");
    assert_eq!(
        failed(&session.exec("setTimeout('code')")),
        "Script error:\nsetTimeout expects a function callback"
    );
    let stuck = session.exec("text('kept'); await new Promise(() => {})");
    assert_eq!(
        failed(&stuck),
        "kept\nScript error:\nthe script awaits a promise that nothing can settle"
    );
}

#[test]
fn exit_ends_the_script_whatever_catches_it() {
    let session = Session::new();
    let ended = session.exec(
        "text('kept');
         try { exit() } catch { text('caught') } finally { store('late', 1); await tools.tick_tock() }
         for (;;) {}",
    );
    assert_eq!(completed(&ended), "kept");
    assert_eq!(session.ticks.load(Ordering::Relaxed), 0);
    let later = session.exec(
        "setTimeout(() => { text('exiting'); exit() }, 1); await new Promise(done => setTimeout(done, 9000)); text('no')",
    );
    assert_eq!(completed(&later), "exiting");
}

#[test]
fn a_script_has_no_way_out_but_its_tools() {
    let session = Session::new();
    let globals = session.exec(
        "text(['console', 'process', 'require', 'fetch', 'Atomics', 'SharedArrayBuffer', 'WebAssembly',
               'audio', 'generatedImage', 'host'].map(name => typeof globalThis[name]))",
    );
    let undefined = json!(vec!["undefined"; 10]).to_string();
    assert_eq!(completed(&globals), undefined);
    for source in ["import 'fs'", "await import('fs')"] {
        let outcome = session.exec(source);
        assert!(failed(&outcome).starts_with("Script error:\n"));
    }
}

#[test]
fn a_yielded_script_runs_on_and_answers_only_its_own_conversation() {
    let session = Session::named("yields");
    let first = session.exec(
        "text('one'); await yield_control(); await tools.tick_tock(); text('two');
         yield_control(); text('three')",
    );
    let id = cell(&first);
    assert_eq!(
        output(&first, &format!("Script running with cell ID {id}")),
        "one"
    );
    // Nobody waits now, so the second yield hands nothing over.
    let deadline = Instant::now() + Duration::from_secs(5);
    while session.ticks.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
        sleep(Duration::from_millis(5));
    }
    assert_eq!(session.ticks.load(Ordering::Relaxed), 1);
    sleep(Duration::from_millis(50));

    let mut other = Session::new();
    other.context.conversation = "yields-other".into();
    let missing = format!("Script error:\nexec cell {id} not found");
    assert_eq!(failed(&other.wait(json!({"cell_id": id}))), missing);
    let rest = session.wait(json!({"cell_id": id}));
    assert_eq!(completed(&rest), "two\nthree");
    assert_eq!(failed(&session.wait(json!({"cell_id": id}))), missing);
}

#[test]
fn a_terminated_script_stops() {
    let session = Session::named("terminates");
    // Wait for an actual tool call before stopping, even on a busy runner.
    let busy = session.exec(
        "await tools.tick_tock(); text('start'); await yield_control();
         for (;;) { await new Promise(done => setTimeout(done, 25)); await tools.tick_tock() }",
    );
    let id = cell(&busy);
    assert_eq!(
        output(&busy, &format!("Script running with cell ID {id}")),
        "start"
    );
    let stopped = session.wait(json!({"cell_id": id, "terminate": true}));
    assert!(stopped.ok, "{stopped:?}");
    assert_eq!(output(&stopped, "Script terminated"), "");
    sleep(Duration::from_millis(50));
    let ticks = session.ticks.load(Ordering::Relaxed);
    assert!(ticks > 0);
    sleep(Duration::from_millis(200));
    assert_eq!(session.ticks.load(Ordering::Relaxed), ticks);

    // A script that never gives way is interrupted too.
    let started = Instant::now();
    let spin = session.exec("// @exec: {\"yield_time_ms\": 100}\nfor (;;) {}");
    let stopped = session.wait(json!({"cell_id": cell(&spin), "terminate": true}));
    assert_eq!(output(&stopped, "Script terminated"), "");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_script_is_bounded() {
    let session = Session::new();
    let calls = session.exec("for (;;) await tools.tick_tock()");
    assert_eq!(
        failed(&calls),
        "Script error:\nan exec script can make at most 128 tool calls"
    );
    assert_eq!(session.ticks.load(Ordering::Relaxed), 128);
    let memory =
        session.exec("const all = []; for (;;) all.push('x'.repeat(1 << 20) + all.length)");
    assert!(failed(&memory).contains("out of memory"), "{memory:?}");
    let stack = session.exec("(function again() { again() })()");
    assert!(!failed(&stack).is_empty());
    let long = session.exec("text('a'.repeat(100000) + 'z'); text('b')");
    let text = completed(&long);
    assert!(text.starts_with("Warning: truncated output (original token count: 25001)"));
    assert!(text.ends_with("z\nb") && text.len() < 41_000);
    let flood = session.exec("for (let i = 0; i < 100; i++) text('c'.repeat(10000))");
    assert!(completed(&flood).ends_with("[exec output limit reached: omitted 47 text items]"));
}

/// A tool that ends the turn or answers later stops the script, and its
/// outcome is the call's.
#[test]
fn a_question_stops_the_script() {
    let session = Session::new();
    let asked = session.exec(
        "text('asking'); try { await tools.ask() } catch {} text('no'); await tools.tick_tock()",
    );
    assert_eq!(output(&asked, "Script terminated"), "asking\nasked");
    assert_eq!(asked.pending, Some(Pending::new("q1", "question")));
    assert_eq!(session.ticks.load(Ordering::Relaxed), 0);
}

#[test]
fn a_first_line_pragma_is_checked_as_codex_checks_it() {
    let session = Session::new();
    let error = |source: &str| {
        let arguments = json!({"input": source});
        let result = session.tools[0]
            .handler
            .call(&session.context, arguments.as_object().unwrap());
        result.unwrap_err().message
    };
    let object = "exec pragma must be a JSON object with supported fields `yield_time_ms` and `max_output_tokens`";
    assert!(error(" \n").starts_with("exec expects raw JavaScript source text (non-empty)."));
    assert_eq!(
        error("// @exec: {\"yield_time_ms\": 1}\n "),
        "exec pragma must be followed by JavaScript source on subsequent lines"
    );
    assert_eq!(error("// @exec:\ntext(1)"), object);
    assert_eq!(error("// @exec: 5\ntext(1)"), object);
    assert!(
        error("// @exec: {\ntext(1)").starts_with("exec pragma must be valid JSON with supported")
    );
    assert_eq!(
        error("// @exec: {\"tokens\": 1}\ntext(1)"),
        "exec pragma only supports `yield_time_ms` and `max_output_tokens`; got `tokens`"
    );
    assert_eq!(
        error("// @exec: {\"yield_time_ms\": 9007199254740992}\ntext(1)"),
        "exec pragma field `yield_time_ms` must be a non-negative safe integer"
    );
    let fine = session.exec("  // @exec: {\"max_output_tokens\": 12}\ntext('abcdef'.repeat(2000))");
    assert!(completed(&fine).len() < 256);
}

#[test]
fn the_vendored_texts_have_unix_line_endings() {
    let vendor = Path::new(env!("CARGO_MANIFEST_DIR")).join("codex/vendor");
    let mut checked = 0;
    for dir in [vendor.clone(), vendor.join("code-mode")] {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                assert!(!fs::read(&path).unwrap().contains(&b'\r'), "{path:?}");
                checked += 1;
            }
        }
    }
    assert!(checked >= 12);
}
