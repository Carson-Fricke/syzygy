//! `apply_patch`: Codex's patch tool over the harness's port of its
//! applier. Each file the patch changes is approved before any is written.

use runtime::engine::ToolOutcome;
use serde_json::{Map, Value, json};

use runtime::workspace::Workspace;
use syzygy_local_tools::Approve;

/// The grammar-constrained format the free-form tool is offered with.
pub(super) fn format() -> Value {
    json!({"type": "grammar", "syntax": "lark", "definition": GRAMMAR})
}

/// How the tool is described to a provider without free-form tools, which
/// passes the patch as the `input` argument.
pub(super) const FUNCTION_DESCRIPTION: &str = "Edit files with a patch. Pass the whole patch as `input`, starting with `*** Begin Patch` and ending with `*** End Patch`. Each file section starts with `*** Add File: <path>`, `*** Delete File: <path>` or `*** Update File: <path>` (optionally followed by `*** Move to: <path>`). Added files list every line prefixed with `+`. Updates give `@@` hunks whose lines start with a space (kept), `-` (removed) or `+` (added), with about three lines of context around each change.";

pub(super) fn function_parameters() -> Value {
    let mut schema = runtime::engine::freeform_schema();
    schema["properties"]["input"]["description"] =
        json!("The whole patch, from `*** Begin Patch` to `*** End Patch`.");
    schema
}

/// Apply the patch in `arguments["input"]`, as Codex answers it.
pub fn apply_patch(
    workspace: &Workspace,
    approve: &dyn Approve,
    arguments: &Map<String, Value>,
) -> ToolOutcome {
    crate::files::apply_with(workspace, approve, arguments, crate::patch_output::applied)
}

/// The tool's name.
pub const NAME: &str = "apply_patch";

/// The freeform tool's description, as Codex offers it.
pub const FREEFORM_DESCRIPTION: &str = "The `apply_patch` tool can be used to edit files. This is a FREEFORM tool, so do not wrap the patch in JSON.";

/// The Lark grammar of the freeform tool's input, as Codex offers it with a
/// single environment. The tool's format is
/// `{"type": "grammar", "syntax": "lark", "definition": GRAMMAR}`.
pub const GRAMMAR: &str = include_str!("apply_patch.lark");
