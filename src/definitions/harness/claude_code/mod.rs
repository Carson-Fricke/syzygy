//! Claude Code's harness for Claude models: its core tools under their own
//! names and schemas, answering in the formats Claude Code sends back, with
//! a system prompt and environment block that cover what Claude Code's do.
//!
//! Names, schemas, result texts and the request's shape follow Claude Code
//! 2.1.347 as captured on the wire. The working prompt and descriptions
//! come from the same sanitized release capture.
//! The profile adds the pinned Agent declaration when delegation is enabled.

mod bash;
pub(crate) mod deferred;
pub mod delegation;
mod pages;
pub(crate) mod project;
mod state;
pub(crate) mod usage;
pub(crate) mod worktree;

use std::{path::Path, path::PathBuf, sync::Arc};

use runtime::{
    engine::{Error, ToolContext, ToolFailure, ToolOutcome, ToolSet, ToolSpec},
    tools::Operation,
};
use serde_json::{Map, Value};

use runtime::workspace::{Workspace, plain};
use syzygy_local_tools::{
    Approve, diff,
    files::{self, Read},
};

/// How the agent is told to work, in our own words.
pub const INSTRUCTIONS: &str = include_str!("prompt.md");

pub fn instructions(root: &Path) -> String {
    INSTRUCTIONS.replace(
        "{memory}",
        &plain(root).join(project::MEMORY).display().to_string(),
    )
}

/// The tools' shared setup.
#[derive(Clone)]
pub struct Setup {
    pub workspace: Workspace,
    /// Where detached commands write their output, which Read may open.
    pub tasks: PathBuf,
    /// The host's running processes, shared by every conversation.
    pub processes: Arc<dyn syzygy_local_tools::shell::BatchShell>,
    pub permissions: runtime::engine::configuration::PermissionMode,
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
    /// The model's id, such as `claude-opus-5-5`.
    pub model: Option<&'a str>,
    /// Today, as `YYYY-MM-DD`.
    pub date: &'a str,
}

/// The environment block, sent with the system prompt.
pub fn environment(environment: &Environment<'_>) -> String {
    let mut text = format!(
        "# Environment\nYou have been invoked in the following environment: \n - Primary working directory: {}\n - Is a git repository: {}\n - Platform: {}\n - Shell: bash\n - OS Version: {}\n{}",
        plain(environment.cwd).display(),
        environment.git,
        environment.platform,
        environment.os,
        include_str!("environment.md"),
    );
    if let Some(model) = environment.model {
        if let Some((family, _)) = delegation::MODELS.iter().find(|(_, id)| *id == model) {
            let (major, minor) = model.rsplit_once('-').expect("versioned model");
            let major = major.rsplit('-').next().unwrap_or_default();
            let name = format!(
                "{}{} {major}.{minor}",
                family[..1].to_ascii_uppercase(),
                &family[1..]
            );
            text.push_str(&format!("\n\nYou are powered by the model named {name}. The exact model ID is {model}. Assistant knowledge cutoff is June 2026."));
        } else {
            text.push_str(&format!("\n\nYou are running as the model {model}."));
        }
    }
    text
}

/// Claude Code 2.1.347. The declarations and working prompt are pinned to
/// the sanitized loopback capture documented in tests/fixtures/PROVENANCE.md.
fn spec(name: &str, operation: Operation) -> ToolSpec {
    static SCHEMAS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    let entry = &SCHEMAS.get_or_init(|| {
        serde_json::from_str(include_str!("tools.json")).expect("pinned tool declarations")
    })[name];
    ToolSpec {
        name: name.into(),
        description: entry["description"]
            .as_str()
            .expect("tool description")
            .into(),
        parameters: entry["input_schema"].clone(),
        operation,
        strict: false,
    }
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

fn issue(issue: files::FileIssue) -> String {
    use files::FileIssue;
    let message = match issue {
        FileIssue::Failure(message) => return message,
        FileIssue::Refused(message) => message,
        issue @ (FileIssue::Missing(_)
        | FileIssue::SearchPath { .. }
        | FileIssue::Binary(_)
        | FileIssue::ChangedDuringApproval(_)) => crate::files::read_issue(issue),
        FileIssue::Stale => {
            "Read the current version of this file before editing or overwriting it.".into()
        }
        FileIssue::Unchanged => {
            "No changes to make: old_string and new_string are exactly the same.".into()
        }
        FileIssue::Exists => "Cannot create new file - file already exists.".into(),
        FileIssue::NoMatch(needle) => {
            format!("String to replace not found in file.\nString: {needle}")
        }
        FileIssue::Ambiguous { count, needle } => format!(
            "Found {count} matches of the string to replace, but replace_all is false. To replace all occurrences, set replace_all to true. To replace only one occurrence, please provide more context to uniquely identify the instance.\nString: {needle}"
        ),
    };
    format!("<tool_use_error>{message}</tool_use_error>")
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
        Some(tasks) if Path::new(path).is_absolute() && tasks.resolve(path).is_ok() => tasks,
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
        permissions: setup.permissions,
        approve: Arc::clone(&setup.approve),
    }
}

/// Claude Code's Read.
pub fn read(setup: &Setup, arguments: &Map<String, Value>) -> ToolOutcome {
    read_versioned(setup, arguments, &mut Version::default())
}

fn read_versioned(
    setup: &Setup,
    arguments: &Map<String, Value>,
    version: &mut Version<'_>,
) -> ToolOutcome {
    let path = string(arguments, "file_path").unwrap_or_default();
    let tasks = Workspace::new(&setup.tasks).ok();
    let workspace = reading(setup, &tasks, path);
    let offset = count(arguments, "offset");
    let limit = count(arguments, "limit")
        .filter(|limit| *limit > 0)
        .or_else(|| {
            (arguments.get("allow_large").and_then(Value::as_bool) == Some(true))
                .then_some(usize::MAX)
        });
    let result = if matches!(version.previous, files::Previous::Read { .. }) {
        files::read_snapshot(workspace, path, offset, limit, |bytes| {
            version.committed = Some(runtime::storage::file_hash(bytes))
        })
    } else {
        files::read(workspace, path, offset, limit)
    };
    match result {
        Ok(Read::Text(page)) => ToolOutcome::ok(if !page.lines.is_empty() {
            page.numbered("\t")
        } else if page.total == Some(0) {
            "<system-reminder>Warning: the file exists but the contents are empty.</system-reminder>".into()
        } else {
            format!(
                "<system-reminder>Warning: the file exists but is shorter than the provided offset ({}). The file has {} lines.</system-reminder>",
                offset.unwrap_or(1),
                page.total.unwrap_or_default()
            )
        }),
        Ok(Read::Image { media_type, data }) => crate::files::image(media_type, data),
        Ok(Read::Document { media_type, data }) => {
            if let Some(pages) = string(arguments, "pages") {
                return pages::render(&data, pages, || setup.processes.cancelled())
                    .unwrap_or_else(|err| ToolOutcome::failed(ToolFailure::new("Read", err)));
            }
            crate::files::document(path, media_type, data)
        }
        Err(issue) => {
            ToolOutcome::failed(ToolFailure::new("Read", crate::files::read_issue(issue)))
        }
    }
}

fn changed(
    setup: &Setup,
    tool: &str,
    args: &Map<String, Value>,
    result: Result<files::Written, String>,
    version: &mut Version<'_>,
) -> ToolOutcome {
    match result {
        Ok(written) => {
            version.committed = Some(written.sha256);
            let path = setup.workspace.relative(&written.path);
            let name = string(args, "file_path").unwrap_or_default();
            let text = match tool {
                "Write" if written.before.is_none() => format!(
                    "File created successfully at: {name} (file state is current in your context — no need to Read it back)"
                ),
                "Write" => format!(
                    "The file {name} has been updated successfully. (file state is current in your context — no need to Read it back)"
                ),
                _ if written.before.is_some()
                    && args.get("replace_all") == Some(&Value::Bool(true)) =>
                {
                    format!(
                        "The file {name} has been updated. All occurrences were successfully replaced."
                    )
                }
                _ => format!("The file {name} has been updated successfully."),
            };
            ToolOutcome::ok(text).with_effect(diff::effect(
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
    write_versioned(setup, arguments, &mut Version::default())
}

fn write_versioned(
    setup: &Setup,
    arguments: &Map<String, Value>,
    version: &mut Version<'_>,
) -> ToolOutcome {
    let result = files::write_checked(
        &setup.workspace,
        string(arguments, "file_path").unwrap_or_default(),
        string(arguments, "content").unwrap_or_default(),
        setup.approve.as_ref(),
        version.previous,
    );
    changed(setup, "Write", arguments, result.map_err(issue), version)
}

/// Claude Code's Edit.
pub fn edit(setup: &Setup, arguments: &Map<String, Value>) -> ToolOutcome {
    edit_versioned(setup, arguments, &mut Version::default())
}

fn edit_versioned(
    setup: &Setup,
    arguments: &Map<String, Value>,
    version: &mut Version<'_>,
) -> ToolOutcome {
    let result = files::edit_checked(
        &setup.workspace,
        string(arguments, "file_path").unwrap_or_default(),
        string(arguments, "old_string").unwrap_or_default(),
        string(arguments, "new_string").unwrap_or_default(),
        arguments
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        setup.approve.as_ref(),
        version.previous,
    );
    changed(setup, "Edit", arguments, result.map_err(issue), version)
}

/// Claude Code's Glob.
pub fn glob(setup: &Setup, arguments: &Map<String, Value>) -> ToolOutcome {
    answer(
        "Glob",
        crate::search::glob(
            &setup.workspace,
            string(arguments, "pattern").unwrap_or_default(),
            string(arguments, "path"),
        )
        .map_err(issue),
    )
}

/// Claude Code's Grep.
pub fn grep(setup: &Setup, arguments: &Map<String, Value>) -> ToolOutcome {
    match crate::files::grep_options(arguments.clone()) {
        Ok(options) => answer(
            "Grep",
            crate::search::grep(&setup.workspace, &options, false).map_err(issue),
        ),
        Err(error) => answer(
            "Grep",
            Err(format!("<tool_use_error>{error}</tool_use_error>")),
        ),
    }
}

type Call = fn(&Setup, &Map<String, Value>) -> ToolOutcome;
#[derive(Default)]
struct Version<'a> {
    previous: files::Previous<'a>,
    committed: Option<String>,
}
type FileCall = fn(&Setup, &Map<String, Value>, &mut Version<'_>) -> ToolOutcome;

/// Claude Code's tools, offered at the top level by their own names.
pub fn tools(setup: Setup) -> Result<ToolSet, Error> {
    let mut tools = ToolSet::top_level();
    let shell = shell(&setup);
    tools.add(
        spec("Bash", Operation::Execute),
        crate::shell::Command(
            "command",
            move |context: &ToolContext, arguments: &Map<String, Value>| {
                Ok(shell.call(context, arguments))
            },
        ),
    )?;
    for (name, call) in [("Glob", glob as Call), ("Grep", grep as Call)] {
        let setup = setup.clone();
        tools.add(
            spec(name, Operation::Read),
            move |_: &ToolContext, arguments: &Map<String, Value>| Ok(call(&setup, arguments)),
        )?;
    }
    let calls: [(ToolSpec, FileCall); 3] = [
        (spec("Read", Operation::Read), read_versioned),
        (spec("Write", Operation::Write), write_versioned),
        (spec("Edit", Operation::Write), edit_versioned),
    ];
    for (spec, call) in calls {
        let setup = setup.clone();
        tools.add(
            spec,
            move |context: &ToolContext, arguments: &Map<String, Value>| {
                let result = state::file(&setup, context, arguments, call)?;
                if result.ok
                    && context.tool == "Read"
                    && let Some(path) = string(arguments, "file_path")
                {
                    return project::after_read(&setup.workspace, context, path, result);
                }
                Ok(result)
            },
        )?;
    }
    Ok(tools)
}

/// Presentation for a turn, also used when this harness is hosted independently.
pub fn presentation() -> runtime::contracts::model::Presentation {
    use runtime::contracts::model::{Discovery, DiscoveryPlaceholder, Presentation};
    let deferred = project::extra()
        .as_object()
        .unwrap()
        .keys()
        .filter(|name| project::deferred(name))
        .cloned()
        .collect();
    Presentation {
        turn_notes: true,
        cache_last_turn: true,
        omit_thinking: true,
        sorted_tools: true,
        namespace_prefix: "mcp__".into(),
        compact_text: true,
        block_results: vec!["Agent".into(), "SendMessage".into()],
        discovery: Some(Discovery {
            search: "ToolSearch".into(),
            deferred,
            placeholder:Some(DiscoveryPlaceholder{
                name:"DeferredToolPlaceholder".into(),
                description:"Reserved placeholder that keeps deferred tool loading active; never call this tool.".into(),
                before: "Write".into(),
            }),
        }),
        use_model_defaults: true,
        ..Default::default()
    }
}
