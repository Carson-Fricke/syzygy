//! Claude Code's harness for Claude models: its core tools under their own
//! names and schemas, answering in the formats Claude Code sends back, with
//! a system prompt and environment block that cover what Claude Code's do.
//!
//! Names, schemas, result texts and the request's shape follow Claude Code
//! 2.1.347 as captured on the wire. The prompt, the tool descriptions and
//! the schemas' field descriptions are our own words: Claude Code's are not
//! copied.
//!
//! Offered: Bash, Read, Write, Edit, Glob and Grep. Not yet: sub-agents,
//! web fetch and search, notebooks, tool search and the task tools.

mod bash;

use std::{path::Path, path::PathBuf, sync::Arc};

use base64::Engine as _;
use runtime::{
    contracts::model::Part,
    engine::{Error, ToolContext, ToolFailure, ToolOutcome, ToolSet, ToolSpec},
    tools::Operation,
};
use serde_json::{Map, Value, json};

use crate::{
    Approve, Workspace, diff,
    files::{self, Read},
    process::Processes,
    search::{self, GrepOptions},
    workspace::plain,
};

/// How the agent is told to work, in our own words.
pub const INSTRUCTIONS: &str = include_str!("prompt.md");

/// The tools' shared setup.
#[derive(Clone)]
pub struct Setup {
    pub workspace: Workspace,
    /// Where detached commands write their output, which Read may open.
    pub tasks: PathBuf,
    /// The host's running processes, shared by every conversation.
    pub processes: Processes,
    pub approve: Arc<dyn Approve>,
}

/// Where the session runs, as the environment block tells the model.
#[derive(Clone, Debug)]
pub struct Environment<'a> {
    pub cwd: &'a Path,
    pub git: bool,
    /// The platform as Node names it: `win32`, `linux` or `darwin`.
    pub platform: &'a str,
    /// The operating system and its version.
    pub os: &'a str,
    /// The model's name and id, such as `Opus 5.5` and `claude-opus-5-5`.
    pub model: Option<(&'a str, &'a str)>,
    /// Today, as `YYYY-MM-DD`.
    pub date: &'a str,
}

/// The environment block, sent with the system prompt.
pub fn environment(environment: &Environment<'_>) -> String {
    let mut text = format!(
        "# Environment\nThis session runs here:\n - Working directory: {}\n - Git repository: {}\n - Platform: {}\n - Shell: bash\n - Operating system: {}\n - Date: {}",
        plain(environment.cwd).display(),
        if environment.git { "yes" } else { "no" },
        environment.platform,
        environment.os,
        environment.date,
    );
    if let Some((name, id)) = environment.model {
        text.push_str(&format!("\n\nYou are {name}, model id {id}."));
    }
    text
}

const SCHEMA: &str = "https://json-schema.org/draft/2020-12/schema";

fn spec(name: &str, description: &str, operation: Operation, mut parameters: Value) -> ToolSpec {
    parameters["$schema"] = json!(SCHEMA);
    parameters["type"] = json!("object");
    parameters["additionalProperties"] = json!(false);
    ToolSpec {
        name: name.into(),
        description: description.into(),
        parameters,
        operation,
        strict: false,
    }
}

fn bash_spec() -> ToolSpec {
    spec(
        "Bash",
        "Run a command line in bash and return what it printed. On Windows this is Git Bash, so use POSIX syntax and forward slashes; Windows programs see `/c/...` paths converted only when they are arguments.\n\nEach call starts a new shell in the working directory: `cd`, variables and functions do not carry over. Prefer Read, Write, Edit, Glob and Grep to shell commands for reading, changing and searching files. Output past 30000 characters is cut from its middle.\n\nA command runs for up to `timeout` milliseconds (2 minutes by default, 10 at most). With `run_in_background` it runs detached, writing its output to a file you can Read, and a notice arrives when it ends.",
        Operation::Execute,
        json!({
            "properties": {
                "command": {"description": "The command line to run", "type": "string"},
                "timeout": {"description": "How long it may run, in milliseconds; at most 600000 in the foreground", "type": "number"},
                "description": {"description": "What the command does, in a few plain words for the user, who may not see the command itself; for example \"List the files in this folder\"", "type": "string"},
                "run_in_background": {"description": "Run it detached. `timeout` then limits how long it may run (600000 ms by default, 7200000 at most).", "type": "boolean"},
                "dangerouslyDisableSandbox": {"description": "Run outside the sandbox. Commands here have no sandbox, so this changes nothing.", "type": "boolean"}
            },
            "required": ["command"]
        }),
    )
}

fn read_spec() -> ToolSpec {
    spec(
        "Read",
        "Read a file by its absolute path. Text comes back as numbered lines, `N` then a tab then the line, up to 2000 lines from `offset`; read a large file in parts. Images come back as images and PDFs as documents. Reading a directory fails; use Glob or Bash to list one.",
        Operation::Read,
        json!({
            "properties": {
                "file_path": {"description": "The file's absolute path", "type": "string"},
                "offset": {"description": "The first line to read, counted from 1; only for files too long to read at once", "type": "integer", "minimum": 0, "maximum": 9007199254740991u64},
                "limit": {"description": "How many lines to read; only for files too long to read at once", "type": "integer", "exclusiveMinimum": 0, "maximum": 9007199254740991u64},
                "pages": {"description": "For a PDF, the pages to read, such as \"1-5\" or \"3\"; up to 20 at a time", "type": "string"},
                "allow_large": {"description": "Read a text file even past the usual size limit, when all of it is really needed", "type": "boolean"}
            },
            "required": ["file_path"]
        }),
    )
}

fn write_spec() -> ToolSpec {
    spec(
        "Write",
        "Create a file, or replace everything in one. To change part of a file, use Edit.",
        Operation::Write,
        json!({
            "properties": {
                "file_path": {"description": "The file's absolute path", "type": "string"},
                "content": {"description": "Everything the file should hold", "type": "string"}
            },
            "required": ["file_path", "content"]
        }),
    )
}

fn edit_spec() -> ToolSpec {
    spec(
        "Edit",
        "Replace text in a file. `old_string` must match the file exactly, indentation included, and occur once, unless `replace_all` is set. Leave out the line numbers and tab that Read puts before each line.",
        Operation::Write,
        json!({
            "properties": {
                "file_path": {"description": "The file's absolute path", "type": "string"},
                "old_string": {"description": "The text to find", "type": "string"},
                "new_string": {"description": "What to put in its place; it must differ from old_string", "type": "string"},
                "replace_all": {"description": "Replace every occurrence instead of exactly one", "default": false, "type": "boolean"}
            },
            "required": ["file_path", "old_string", "new_string"]
        }),
    )
}

fn glob_spec() -> ToolSpec {
    spec(
        "Glob",
        "Find files whose paths match a glob pattern such as `**/*.rs` or `src/**/*.ts`. Paths come back oldest modified first, at most 100.",
        Operation::Read,
        json!({
            "properties": {
                "pattern": {"description": "The glob pattern", "type": "string"},
                "path": {"description": "The directory to search; leave it out for the working directory rather than passing \"undefined\" or \"null\"", "type": "string"}
            },
            "required": ["pattern"]
        }),
    )
}

fn grep_spec() -> ToolSpec {
    spec(
        "Grep",
        "Search file contents with a regular expression in ripgrep's syntax, where literal braces need escaping. `output_mode` picks what comes back: the paths of matching files (the default), the matching lines, or counts. Narrow the files with `glob` or `type`. Prefer this to running grep or rg in Bash.",
        Operation::Read,
        json!({
            "properties": {
                "pattern": {"description": "The regular expression to find", "type": "string"},
                "path": {"description": "The file or directory to search; the working directory by default", "type": "string"},
                "glob": {"description": "Globs that pick the files to search, such as \"*.rs\" or \"*.{ts,tsx}\"; separate several with spaces, or commas outside braces", "type": "string"},
                "output_mode": {"description": "\"content\" for matching lines, \"files_with_matches\" for paths (the default) or \"count\" for counts per file", "type": "string", "enum": ["content", "files_with_matches", "count"]},
                "-B": {"description": "Lines to show before each match; content mode only", "type": "number"},
                "-A": {"description": "Lines to show after each match; content mode only", "type": "number"},
                "-C": {"description": "Another name for context", "type": "number"},
                "context": {"description": "Lines to show before and after each match; content mode only", "type": "number"},
                "-n": {"description": "Number the lines shown; content mode only, on by default", "type": "boolean"},
                "-i": {"description": "Ignore case", "type": "boolean"},
                "-o": {"description": "Show only the matching part of each line, one match a line; content mode only", "type": "boolean"},
                "type": {"description": "Search only files of this ripgrep type, such as rust, py or js", "type": "string"},
                "head_limit": {"description": "Show at most this many lines, paths or counts; 250 by default, 0 for all", "type": "number"},
                "offset": {"description": "Skip this many lines, paths or counts first; 0 by default", "type": "number"},
                "multiline": {"description": "Let the pattern span lines, with `.` matching line breaks", "type": "boolean"}
            },
            "required": ["pattern"]
        }),
    )
}

fn string<'a>(arguments: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    arguments.get(key).and_then(Value::as_str)
}

fn count(arguments: &Map<String, Value>, key: &str) -> Option<usize> {
    arguments
        .get(key)
        .and_then(Value::as_f64)
        .filter(|n| *n >= 0.0)
        .map(|n| n as usize)
}

fn answer(tool: &str, result: Result<String, String>) -> ToolOutcome {
    match result {
        Ok(text) => ToolOutcome::ok(text),
        Err(text) => ToolOutcome::failed(ToolFailure::new(tool, text)),
    }
}

/// The workspace a path is read from: the tasks directory for the output
/// file of a detached command, the workspace otherwise.
fn reading<'a>(setup: &'a Setup, tasks: &'a Option<Workspace>, path: &str) -> &'a Workspace {
    match tasks {
        Some(tasks)
            if Path::new(path).is_absolute()
                && plain(Path::new(path)).starts_with(plain(tasks.root())) =>
        {
            tasks
        }
        _ => &setup.workspace,
    }
}

/// Claude Code's Bash.
pub fn bash(setup: &Setup, context: &ToolContext, arguments: &Map<String, Value>) -> ToolOutcome {
    shell(setup).call(context, arguments)
}

fn shell(setup: &Setup) -> bash::Bash {
    bash::Bash {
        workspace: setup.workspace.clone(),
        tasks: setup.tasks.clone(),
        processes: setup.processes.clone(),
        approve: Arc::clone(&setup.approve),
    }
}

/// Claude Code's Read.
pub fn read(setup: &Setup, arguments: &Map<String, Value>) -> ToolOutcome {
    let path = string(arguments, "file_path").unwrap_or_default();
    let tasks = Workspace::new(&setup.tasks).ok();
    let workspace = reading(setup, &tasks, path);
    let encode = |data: Vec<u8>| base64::engine::general_purpose::STANDARD.encode(data);
    match files::read(
        workspace,
        path,
        count(arguments, "offset"),
        count(arguments, "limit"),
    ) {
        Ok(Read::Text(text)) => ToolOutcome::ok(text),
        Ok(Read::Image { media_type, data }) => ToolOutcome::ok("").with_part(Part::Image {
            media_type: media_type.into(),
            data: encode(data),
        }),
        Ok(Read::Document { media_type, data }) => {
            let name = Path::new(path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());
            ToolOutcome::ok("").with_part(Part::Document {
                media_type: media_type.into(),
                data: encode(data),
                name,
            })
        }
        Err(text) => ToolOutcome::failed(ToolFailure::new("Read", text)),
    }
}

fn changed(setup: &Setup, tool: &str, result: Result<files::Written, String>) -> ToolOutcome {
    match result {
        Ok(written) => {
            let path = setup.workspace.relative(&written.path);
            ToolOutcome::ok(written.text).with_effect(diff::effect(
                &path,
                written.before.as_deref(),
                Some(&written.after),
            ))
        }
        Err(text) => ToolOutcome::failed(ToolFailure::new(tool, text)),
    }
}

/// Claude Code's Write.
pub fn write(setup: &Setup, arguments: &Map<String, Value>) -> ToolOutcome {
    let result = files::write(
        &setup.workspace,
        string(arguments, "file_path").unwrap_or_default(),
        string(arguments, "content").unwrap_or_default(),
        setup.approve.as_ref(),
    );
    changed(setup, "Write", result)
}

/// Claude Code's Edit.
pub fn edit(setup: &Setup, arguments: &Map<String, Value>) -> ToolOutcome {
    let result = files::edit(
        &setup.workspace,
        string(arguments, "file_path").unwrap_or_default(),
        string(arguments, "old_string").unwrap_or_default(),
        string(arguments, "new_string").unwrap_or_default(),
        arguments
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        setup.approve.as_ref(),
    );
    changed(setup, "Edit", result)
}

/// Claude Code's Glob.
pub fn glob(setup: &Setup, arguments: &Map<String, Value>) -> ToolOutcome {
    answer(
        "Glob",
        search::glob(
            &setup.workspace,
            string(arguments, "pattern").unwrap_or_default(),
            string(arguments, "path"),
        ),
    )
}

/// Claude Code's Grep.
pub fn grep(setup: &Setup, arguments: &Map<String, Value>) -> ToolOutcome {
    match serde_json::from_value::<GrepOptions>(Value::Object(arguments.clone())) {
        Ok(options) => answer("Grep", search::grep(&setup.workspace, &options)),
        Err(error) => answer(
            "Grep",
            Err(format!("<tool_use_error>{error}</tool_use_error>")),
        ),
    }
}

type Call = fn(&Setup, &Map<String, Value>) -> ToolOutcome;

/// Claude Code's tools, offered at the top level by their own names.
pub fn tools(setup: Setup) -> Result<ToolSet, Error> {
    let mut tools = ToolSet::top_level();
    let shell = shell(&setup);
    tools.add(
        bash_spec(),
        move |context: &ToolContext, arguments: &Map<String, Value>| {
            Ok(shell.call(context, arguments))
        },
    )?;
    let calls: [(ToolSpec, Call); 5] = [
        (read_spec(), read),
        (write_spec(), write),
        (edit_spec(), edit),
        (glob_spec(), glob),
        (grep_spec(), grep),
    ];
    for (spec, call) in calls {
        let setup = setup.clone();
        tools.add(
            spec,
            move |_: &ToolContext, arguments: &Map<String, Value>| Ok(call(&setup, arguments)),
        )?;
    }
    Ok(tools)
}
