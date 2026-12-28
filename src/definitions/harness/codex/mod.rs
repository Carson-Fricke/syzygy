//! Codex's harness for OpenAI models: each model's instructions, the
//! context it sends before the first prompt, and its native tools, as the
//! Codex CLI offers them. [`models`] says which model gets which.
//!
//! The catalog and core declarations come from openai/codex at rust-v0.179.0.
//! The collaboration and compaction contracts follow the App Server capture
//! pinned by VERSION. See tests/fixtures/PROVENANCE.md and ../third_party/codex
//! for the sources and Apache License 2.0 notices.

pub(crate) mod collaboration;
pub use collaboration::{MAX_WORKERS, report};
mod edit;
mod exec;
pub mod models;
pub(crate) mod project;
pub(crate) mod tools;

use std::{path::Path, sync::Arc};

use base64::Engine as _;
use runtime::{
    contracts::model::Part,
    engine::{
        Error, ToolContext, ToolFailure, ToolOutcome, ToolSet, ToolSpec, configuration::Declaration,
    },
    tools::Operation,
};
use serde_json::{Map, Value, json};

pub use edit::apply_patch;
pub(crate) use exec::truncate_middle;
pub use exec::{Exec, approx_token_count, truncate};

use crate::code_mode::{Nested, Returns};
use runtime::workspace::{Workspace, plain};
use syzygy_local_tools::{Approve, process::Interpreter};

/// App Server reference. The base model catalog retains its independent source pin.
pub const VERSION: &str = "0.180.0-alpha.5";

/// How many tokens of a command's output the model reads, at most.
pub const TRUNCATION_TOKENS: usize = 10_000;

const DANGER_FULL_ACCESS: &str = include_str!("vendor/permissions/danger_full_access.md");
const UNLESS_TRUSTED: &str = include_str!("vendor/permissions/unless_trusted.md");
const NEVER_FULL_ACCESS: &str = include_str!("vendor/permissions/never_full_access.md");
const NEVER: &str = include_str!("vendor/permissions/never.md");

pub use runtime::engine::configuration::PermissionMode;

/// Accepting edits is local. The command approval policy is still untrusted.
pub(crate) fn approval(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Ask | PermissionMode::AcceptEdits => UNLESS_TRUSTED,
        PermissionMode::ReadOnly => NEVER,
        PermissionMode::Autonomous => NEVER_FULL_ACCESS,
    }
}

pub fn permissions(approvals: PermissionMode) -> String {
    let sandbox = if approvals == PermissionMode::ReadOnly {
        "Filesystem sandboxing defines which files can be read or written. `sandbox_mode` is `read-only`: The sandbox only permits reading files. Network access is restricted.".to_owned()
    } else {
        DANGER_FULL_ACCESS.replace("{{ network_access }}", "enabled")
    };
    // The pinned Windows App Server terminates the policy with CRLF.
    format!(
        "<permissions instructions>\n{}\n{}\r\n</permissions instructions>",
        sandbox.trim_end(),
        approval(approvals).trim_end()
    )
}

/// Where the session runs, as the context message tells the model.
#[derive(Clone, Debug)]
pub struct Environment<'a> {
    pub cwd: &'a Path,
    /// The shell's name, such as `powershell`, `pwsh`, `bash` or `zsh`.
    pub shell: &'a str,
    /// Today, as `YYYY-MM-DD`.
    pub date: &'a str,
    /// An IANA time zone, such as `America/Los_Angeles`.
    pub timezone: &'a str,
}

/// The environment context, sent as a user message before the first
/// prompt.
pub fn environment_context(
    environment: &Environment<'_>,
    mode: PermissionMode,
    full: bool,
) -> String {
    let cwd = environment.cwd.display();
    let shell = match environment.shell {
        "pwsh" => "powershell",
        shell => shell,
    };
    let profile = match mode {
        PermissionMode::ReadOnly => {
            r#"<permission_profile type="managed"><file_system type="restricted"><entry access="read"><special>:root</special></entry></file_system></permission_profile>"#
        }
        _ => {
            r#"<permission_profile type="disabled"><file_system type="unrestricted" /></permission_profile>"#
        }
    };
    let location = if full {
        format!("  <cwd>{cwd}</cwd>\n  <shell>{shell}</shell>\n")
    } else {
        String::new()
    };
    format!(
        "<environment_context>\n{location}  <current_date>{}</current_date>\n  <timezone>{}</timezone>\n  <filesystem><workspace_roots><root>{cwd}</root></workspace_roots>{profile}</filesystem>\n</environment_context>",
        environment.date, environment.timezone
    )
}

/// The tools' shared setup.
#[derive(Clone)]
pub struct Setup {
    pub workspace: Workspace,
    /// The user's shell, as [`Interpreter::user`] finds it.
    pub shell: Interpreter,
    /// The host's running processes, shared by every conversation.
    pub processes: Arc<dyn syzygy_local_tools::shell::InteractiveSessions>,
    pub permissions: runtime::engine::configuration::PermissionMode,
    pub approve: Arc<dyn Approve>,
    /// Whether the provider takes free-form tools. Codex's `apply_patch`
    /// is one; elsewhere it takes the patch as a JSON argument.
    pub custom_tools: bool,
}

/// Codex's tools, offered at the top level by their own names.
pub fn tools(setup: Setup) -> Result<ToolSet, Error> {
    build(setup, false)
}

/// Codex's tools as a code mode script calls them. They return objects,
/// as [`nested`] declares.
pub fn nested_tools(setup: Setup) -> Result<ToolSet, Error> {
    build(setup, true)
}

/// `declaration` as a script sees it. `own` are the declarations of
/// [`nested_tools`]: only those return objects, whatever another tool is
/// called.
pub(crate) fn nested<'a>(
    declaration: &Declaration,
    mut own: impl Iterator<Item = &'a Declaration>,
) -> Nested {
    let returns = match declaration.name() {
        _ if !own.any(|own| own == declaration) => Returns::Text,
        "clock__curr_time" => Returns::Object(Some(
            json!({"type":"object","properties":{"current_time":{"type":"string","description":"Current UTC time formatted as YYYY-MM-DD HH:MM:SS UTC."}},"required":["current_time"]}),
        )),
        n if n.starts_with("goals__")
            || n.starts_with("list_mcp_")
            || matches!(n, "read_mcp_resource" | "call_mcp_tool") =>
        {
            Returns::Object(None)
        }
        "exec_command" | "write_stdin" => Returns::Object(Some(exec::output_schema())),
        "view_image" => Returns::Object(Some(json!({
            "type": "object",
            "properties": {
                "image_url": {"type": "string", "description": "Data URL for the loaded image."}
            },
            "required": ["image_url"],
            "additionalProperties": false
        }))),
        // Codex gives a script an empty object once a patch is applied.
        syzygy_local_tools::patch::NAME => Returns::Object(None),
        _ => Returns::Text,
    };
    Nested {
        declaration: declaration.clone(),
        returns,
    }
}

fn build(setup: Setup, nested: bool) -> Result<ToolSet, Error> {
    let exec = if nested {
        Exec::nested(&setup)
    } else {
        Exec::new(&setup)
    };
    let mut tools = ToolSet::top_level();
    tools.add(
        exec::exec_command_spec(&setup.shell, nested),
        crate::shell::Command("cmd", exec::tool(&exec, Exec::exec_command)),
    )?;
    tools.add(
        exec::write_stdin_spec(nested),
        exec::tool(&exec, Exec::write_stdin),
    )?;
    let (workspace, approve) = (setup.workspace.clone(), Arc::clone(&setup.approve));
    let patch = move |_: &ToolContext, arguments: &Map<String, Value>| {
        Ok(apply_patch(&workspace, approve.as_ref(), arguments))
    };
    if setup.custom_tools {
        tools.add_freeform(
            syzygy_local_tools::patch::NAME,
            syzygy_local_tools::patch::FREEFORM_DESCRIPTION,
            Some(edit::format()),
            Operation::Write,
            patch,
        )?;
    } else {
        tools.add(
            ToolSpec {
                name: syzygy_local_tools::patch::NAME.into(),
                description: edit::FUNCTION_DESCRIPTION.into(),
                parameters: edit::function_parameters(),
                operation: Operation::Write,
                strict: false,
            },
            patch,
        )?;
    }
    let workspace = setup.workspace.clone();
    tools.add(
        view_image_spec(),
        move |_: &ToolContext, arguments: &Map<String, Value>| {
            let outcome = view_image(&workspace, arguments);
            Ok(if nested { as_url(outcome) } else { outcome })
        },
    )?;
    Ok(tools)
}

/// An image result as a script reads it: an object with the image's data URL.
fn as_url(mut outcome: ToolOutcome) -> ToolOutcome {
    if let Some(Part::Image { media_type, data }) = outcome.parts.pop() {
        outcome
            .result
            .insert("image_url".into(), image_url(&media_type, &data).into());
    }
    outcome
}

/// Base64 `data` as a data URL.
pub(crate) fn image_url(media_type: &str, data: &str) -> String {
    format!("data:{media_type};base64,{data}")
}

fn view_image_spec() -> ToolSpec {
    ToolSpec {
        name: "view_image".into(),
        description: "View a local image file from the filesystem when visual inspection is needed. Use this for images already available on disk.".into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Local filesystem path to an image file."}
            },
            "required": ["path"],
            "additionalProperties": false
        }),
        operation: Operation::Read,
        strict: false,
    }
}

/// The image's media type, from its leading bytes.
pub(crate) fn image_type(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("image/webp"),
        _ => None,
    }
}

/// `view_image`: the image at `path` for the model to see, as it is on disk.
pub fn view_image(workspace: &Workspace, arguments: &Map<String, Value>) -> ToolOutcome {
    let path = arguments
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let failed = |message: String| ToolOutcome::failed(ToolFailure::new("view_image", message));
    let resolved = match workspace.resolve(path) {
        Ok(resolved) => resolved,
        Err(error) => return failed(format!("unable to locate image at `{path}`: {error}")),
    };
    let resolved = plain(&resolved);
    let bytes = match std::fs::read(&resolved) {
        Ok(bytes) => bytes,
        Err(error) => {
            return failed(format!(
                "unable to locate image at `{}`: {error}",
                resolved.display()
            ));
        }
    };
    let Some(media_type) = image_type(&bytes) else {
        return failed(format!(
            "unable to process image at `{}`: unsupported image format",
            resolved.display()
        ));
    };
    ToolOutcome::ok("").with_part(Part::Image {
        media_type: media_type.into(),
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}
