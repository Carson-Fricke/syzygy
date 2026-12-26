//! `apply_patch`: Codex's patch tool over the harness's port of its
//! applier. Each file the patch changes is approved before any is written.

use std::time::Instant;

use runtime::{
    contracts::model::ToolEffect,
    engine::{ToolFailure, ToolOutcome},
};
use serde_json::{Map, Value, json};

use runtime::workspace::Workspace;
use syzygy_local_tools::{
    Approval, Approve, diff,
    patch::{self, Change, Kind},
};

/// The grammar-constrained format the free-form tool is offered with.
pub(super) fn format() -> Value {
    json!({"type": "grammar", "syntax": "lark", "definition": patch::GRAMMAR})
}

/// How the tool is described to a provider without free-form tools, which
/// passes the patch as the `input` argument.
pub(super) const FUNCTION_DESCRIPTION: &str = "Edit files with a patch. Pass the whole patch as `input`, starting with `*** Begin Patch` and ending with `*** End Patch`. Each file section starts with `*** Add File: <path>`, `*** Delete File: <path>` or `*** Update File: <path>` (optionally followed by `*** Move to: <path>`). Added files list every line prefixed with `+`. Updates give `@@` hunks whose lines start with a space (kept), `-` (removed) or `+` (added), with about three lines of context around each change.";

pub(super) fn function_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "input": {"type": "string", "description": "The whole patch, from `*** Begin Patch` to `*** End Patch`."}
        },
        "required": ["input"],
        "additionalProperties": false
    })
}

fn failed(message: String) -> ToolOutcome {
    ToolOutcome::failed(ToolFailure::new("apply_patch", message))
}

/// The log's record of each file a change touched.
fn effects(workspace: &Workspace, change: &Change) -> Vec<ToolEffect> {
    let path = workspace.relative(&change.path);
    match &change.kind {
        Kind::Update {
            move_to: Some(destination),
        } => vec![
            diff::effect(&path, change.before.as_deref(), None),
            diff::effect(
                &workspace.relative(&destination.path),
                destination.before.as_deref(),
                change.after.as_deref(),
            ),
        ],
        _ => vec![diff::effect(
            &path,
            change.before.as_deref(),
            change.after.as_deref(),
        )],
    }
}

/// Apply the patch in `arguments["input"]`, as Codex answers it.
pub fn apply_patch(
    workspace: &Workspace,
    approve: &dyn Approve,
    arguments: &Map<String, Value>,
) -> ToolOutcome {
    let started = Instant::now();
    let input = arguments
        .get("input")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let changes = match patch::plan(workspace, input) {
        Ok(changes) => changes,
        Err(error) => return failed(patch::refused(&error)),
    };
    for change in &changes {
        let ask = |path: &std::path::Path, before: Option<&str>, after: Option<&str>| {
            syzygy_local_tools::approve::request(
                approve,
                Approval::Edit {
                    path,
                    before,
                    after,
                },
            )
        };
        let approved = match &change.kind {
            Kind::Update { move_to: Some(to) } => ask(&change.path, change.before.as_deref(), None)
                .and_then(|ok| {
                    if ok {
                        ask(&to.path, to.before.as_deref(), change.after.as_deref())
                    } else {
                        Ok(false)
                    }
                }),
            _ => ask(
                &change.path,
                change.before.as_deref(),
                change.after.as_deref(),
            ),
        };
        match approved {
            Ok(true) => {}
            Ok(false) => return failed(patch::DECLINED.into()),
            Err(error) => return failed(format!("apply_patch failed: {error}")),
        }
    }
    let _writing = match syzygy_local_tools::approve::writing() {
        Ok(lock) => lock,
        Err(reason) => return failed(reason),
    };
    if patch::plan(workspace, input).as_ref().ok() != Some(&changes) {
        return failed("Patch targets changed during approval. Read them again.".into());
    }
    if let Err(error) = patch::commit(&changes) {
        return failed(patch::not_applied(&error, started.elapsed()));
    }
    changes
        .iter()
        .flat_map(|change| effects(workspace, change))
        .fold(
            ToolOutcome::ok(patch::applied(&changes, started.elapsed())),
            ToolOutcome::with_effect,
        )
}
