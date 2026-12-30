//! Codex's code mode: the model writes JavaScript for `exec`, which calls
//! the granted tools, and `wait` reads a script that outlives its call.
//! Names, grammar and protocol follow openai/codex rust-v0.179.0,
//! codex-rs/core/src/tools/code_mode (Apache-2.0).
//!
//! A script runs in a [`Cell`] on a thread of its own. A cell that yields is
//! kept under its workspace and conversation until it is waited on, ends or
//! expires.

mod cell;
mod describe;
mod script;
mod store;
mod types;

use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};

use runtime::engine::{
    Operation, ToolContext, ToolError, ToolOutcome, ToolSet,
    configuration::{Declaration, RegisteredTool},
};
use serde_json::{Map, Value, json};

use cell::{Cell, End, Output, answer};
pub use describe::{Nested, Returns};
use script::Script;

const GRAMMAR: &str = r#"
start: pragma_source | plain_source
pragma_source: PRAGMA_LINE NEWLINE SOURCE
plain_source: SOURCE

PRAGMA_LINE: /[ \t]*\/\/ @exec:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/
"#;
/// How long `exec` and `wait` wait for a script when the model sets no time.
const EXEC_YIELD_TIME_MS: u64 = 30_000;
const WAIT_YIELD_TIME_MS: u64 = 10_000;
const MAX_OUTPUT_TOKENS: u64 = 10_000;
/// How many yielded cells are kept at once.
const CELLS_KEPT: usize = 64;

/// A cell this process watches. Its script stops when nothing can wait on
/// it any more.
struct Watched(Arc<Cell>);

impl Drop for Watched {
    fn drop(&mut self) {
        self.0.terminate();
    }
}

type Key = (String, String, String);
static CELLS: LazyLock<Mutex<HashMap<Key, Watched>>> = LazyLock::new(Default::default);

fn key(context: &ToolContext, id: &str) -> Key {
    (
        context.workspace.clone(),
        context.conversation.clone(),
        id.into(),
    )
}

/// `exec` and `wait` over `tools`, which `handlers` runs.
pub fn package(mut tools: Vec<Nested>, handlers: Arc<ToolSet>) -> Vec<RegisteredTool> {
    tools.sort_by(|left, right| left.name().cmp(right.name()));
    let exec = Declaration::Freeform {
        name: "exec".into(),
        description: describe::exec(&tools),
        grammar: Some(json!({"type": "grammar", "syntax": "lark", "definition": GRAMMAR})),
    };
    let tools: Arc<[Nested]> = tools.into();
    let wait = Declaration::Function {
        name: "wait".into(),
        description: describe::WAIT.into(),
        schema: json!({
            "type": "object",
            "properties": {
                "cell_id": {"type": "string", "description": "Identifier of the running exec cell."},
                "max_tokens": {"type": "number", "description": "Output token budget for this wait call. Defaults to 10000 tokens."},
                "terminate": {"type": "boolean", "description": "True stops the running exec cell; false or omitted waits for output."},
                "yield_time_ms": {"type": "number", "description": "Wait before yielding more output. Defaults to 10000 ms."}
            },
            "required": ["cell_id"],
            "additionalProperties": false
        }),
        strict: false,
    };
    vec![
        RegisteredTool {
            declaration: exec,
            operation: Operation::Execute,
            handler: Arc::new(
                move |context: &ToolContext, arguments: &Map<String, Value>| {
                    run(context, arguments, &tools, &handlers)
                },
            ),
        },
        RegisteredTool {
            declaration: wait,
            operation: Operation::Execute,
            handler: Arc::new(resume),
        },
    ]
}

/// `exec`: start a script and read its first output.
fn run(
    context: &ToolContext,
    arguments: &Map<String, Value>,
    tools: &Arc<[Nested]>,
    handlers: &Arc<ToolSet>,
) -> Result<ToolOutcome, ToolError> {
    let started = Instant::now();
    let input = arguments
        .get("input")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let source = describe::source(input).map_err(ToolError::new)?;
    let cell = Watched(Arc::new(Cell::new()));
    let script = Script {
        cell: Arc::clone(&cell.0),
        parent: context.clone(),
        handlers: Arc::clone(handlers),
        tools: Arc::clone(tools),
    };
    let code = source.code.to_owned();
    thread::Builder::new()
        .name("exec cell".into())
        .stack_size(script::THREAD_STACK)
        .spawn(move || {
            let cell = Arc::clone(&script.cell);
            let end = catch_unwind(AssertUnwindSafe(|| script.run(&code)))
                .unwrap_or_else(|_| End::Failed("the script's worker stopped".into()));
            cell.end(end);
        })
        .map_err(|error| ToolError::new(error.to_string()))?;
    let id = syzygy_local_tools::process::random_id(20, b"0123456789abcdef");
    read(
        context,
        id,
        cell,
        started,
        source.yield_time_ms.unwrap_or(EXEC_YIELD_TIME_MS),
        source.max_output_tokens,
    )
}

/// `wait`: read more of a yielded script's output, or stop it.
fn resume(context: &ToolContext, arguments: &Map<String, Value>) -> Result<ToolOutcome, ToolError> {
    let started = Instant::now();
    let number = |key: &str| {
        let value = arguments.get(key)?;
        value.as_u64().or_else(|| value.as_f64().map(|n| n as u64))
    };
    let tokens = number("max_tokens");
    let id = arguments
        .get("cell_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let cell = CELLS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&key(context, id));
    let Some(cell) = cell else {
        let missing = End::Failed(format!("exec cell {id} not found"));
        let output = Output::default();
        return Ok(answer("", started, output, Some(missing), budget(tokens)));
    };
    if arguments.get("terminate") == Some(&Value::Bool(true)) {
        let (output, end) = cell.0.terminate();
        return Ok(answer(
            "Script terminated",
            started,
            output,
            end,
            budget(tokens),
        ));
    }
    read(
        context,
        id.to_owned(),
        cell,
        started,
        number("yield_time_ms").unwrap_or(WAIT_YIELD_TIME_MS),
        tokens,
    )
}

fn budget(tokens: Option<u64>) -> usize {
    let tokens = tokens.unwrap_or(MAX_OUTPUT_TOKENS).max(1);
    usize::try_from(tokens).unwrap_or(usize::MAX)
}

/// Wait for a cell to yield or end, and keep it if it is still running.
fn read(
    context: &ToolContext,
    id: String,
    cell: Watched,
    started: Instant,
    yield_time_ms: u64,
    tokens: Option<u64>,
) -> Result<ToolOutcome, ToolError> {
    let delay = Duration::from_millis(yield_time_ms);
    let (output, end) = cell.0.observe(delay);
    let running = format!("Script running with cell ID {id}");
    if end.is_none() {
        let mut cells = CELLS.lock().unwrap_or_else(PoisonError::into_inner);
        cells.retain(|_, cell| cell.0.expires > Instant::now());
        if cells.len() >= CELLS_KEPT {
            return Err("too many suspended cells".into());
        }
        cells.insert(key(context, &id), cell);
    }
    Ok(answer(&running, started, output, end, budget(tokens)))
}
