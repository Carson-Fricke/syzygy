//! File operations for profiles using the shared, unversioned file contract.
use crate::patch_output as output;
use base64::Engine as _;
use runtime::{
    contracts::model::Part,
    engine::{Tool, ToolContext, ToolError, ToolFailure, ToolOutcome},
    workspace::{Workspace, plain},
};
use serde_json::{Map, Value, json};
use std::{path::Path, sync::Arc};
use syzygy_local_tools::{
    Approve, diff,
    files::{self, Read},
    patch, search,
};

pub(crate) fn read_issue(error: files::FileIssue) -> String {
    use files::FileIssue;
    match error {
        FileIssue::Binary(ext) => {
            let kind = ext.map(|s| format!(".{s} ")).unwrap_or_default();
            format!(
                "This tool cannot read binary files. The file appears to be a binary {kind}file."
            )
        }
        FileIssue::Missing(root) => {
            format!("File does not exist. Note: your current working directory is {root}.")
        }
        FileIssue::SearchPath {
            root,
            path,
            directory,
        } => {
            let what = if directory { "Directory" } else { "Path" };
            format!(
                "{what} does not exist: {path}. Note: your current working directory is {root}."
            )
        }
        files::FileIssue::ChangedDuringApproval(path) => {
            format!("{path} changed during approval. Read it again.")
        }
        error => error.message(),
    }
}

pub(crate) struct FileTool {
    pub workspace: Workspace,
    pub approve: Arc<dyn Approve>,
    pub name: String,
    pub dsh: bool,
}

impl Tool for FileTool {
    fn call(
        &self,
        _ctx: &ToolContext,
        args: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError> {
        let ws = &self.workspace;
        let field = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default();
        let number = |key: &str| args.get(key)?.as_u64()?.try_into().ok();
        let name = field("file_path");
        let path = |name: &str| {
            ws.resolve(name)
                .map(|p| plain(&p).display().to_string())
                .map_err(|e| e.to_string())
        };
        let wrap = |content: String| -> Result<ToolOutcome, ToolError> {
            if self.dsh {
                Ok(ToolOutcome::ok(format!(
                    "<path>{}</path>\n<type>file</type>\n<content>\n{content}\n</content>",
                    path(name)?
                )))
            } else {
                Ok(ToolOutcome::ok(content))
            }
        };
        let failure = |why: String| ToolOutcome::failed(ToolFailure::new(&self.name, why));
        match self.name.as_str() {
            "read" => match files::read(ws, name, number("offset"), number("limit")) {
                Ok(Read::Text(mut page)) => {
                    if !self.dsh {
                        return wrap(page.numbered("\t"));
                    }
                    let more = page.total.is_none();
                    if page.lines.last().is_some_and(String::is_empty) {
                        page.lines.pop();
                    }
                    let count = page.first.saturating_sub(1) + page.lines.len();
                    let end = if more {
                        format!("(Showing lines through {count})")
                    } else {
                        format!("(End of file - total {count} lines)")
                    };
                    wrap(format!("{}\n\n{end}", page.numbered(": ")))
                }
                Ok(Read::Image { media_type, data }) => Ok(image(media_type, data)),
                Ok(Read::Document { media_type, data }) => Ok(document(name, media_type, data)),
                Err(e) => Ok(failure(read_issue(e))),
            },
            "write" | "edit" => {
                let editing = self.name == "edit";
                let result = if editing {
                    files::edit_checked(
                        ws,
                        name,
                        field("old_string"),
                        field("new_string"),
                        args.get("replace_all") == Some(&Value::Bool(true)),
                        self.approve.as_ref(),
                        files::Previous::Unchecked,
                    )
                } else {
                    files::write_checked(
                        ws,
                        name,
                        field("content"),
                        self.approve.as_ref(),
                        files::Previous::Unchecked,
                    )
                }
                .map_err(read_issue);
                let change = match result {
                    Ok(c) => c,
                    Err(e) => return Ok(failure(e)),
                };
                let text = if editing {
                    ToolOutcome::ok(format!(
                        "The file {} has been updated successfully.",
                        path(name)?
                    ))
                } else {
                    wrap(if change.before.is_some() {
                        "Updated file".into()
                    } else {
                        "Created file".into()
                    })?
                };
                Ok(text.with_effect(diff::effect(
                    &ws.relative(&change.path),
                    change.before.as_deref(),
                    Some(&change.after),
                )))
            }
            "grep" => {
                let mut options = args.clone();
                if self.dsh {
                    if let Some(include) = options.remove("include") {
                        options.insert("glob".into(), include);
                    }
                    options.insert("output_mode".into(), json!("content"));
                }
                let options = grep_options(options).map_err(|e| e.to_string())?;
                Ok(crate::search::grep(ws, &options, self.dsh)
                    .map(ToolOutcome::ok)
                    .unwrap_or_else(|e| failure(read_issue(e))))
            }
            "glob" => Ok(crate::search::glob(
                ws,
                field("pattern"),
                args.get("path").and_then(Value::as_str),
            )
            .map(ToolOutcome::ok)
            .unwrap_or_else(|issue| failure(read_issue(issue)))),
            "apply_patch" => Ok(apply_with(ws, self.approve.as_ref(), args, |changes, _| {
                output::summary_with(changes, |p| path(p).unwrap_or_else(|_| p.into()))
                    .trim_end()
                    .into()
            })),
            "read_image" => Ok(view_image(ws, name, "read_image")),
            _ => Err(format!("unknown file tool {}", self.name).into()),
        }
    }
}

pub fn image(media_type: &str, data: Vec<u8>) -> ToolOutcome {
    ToolOutcome::ok("").with_part(Part::Image {
        media_type: media_type.into(),
        data: base64::engine::general_purpose::STANDARD.encode(data),
    })
}
pub fn document(path: &str, media_type: &str, data: Vec<u8>) -> ToolOutcome {
    let name = Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned());
    ToolOutcome::ok("").with_part(Part::Document {
        media_type: media_type.into(),
        data: base64::engine::general_purpose::STANDARD.encode(data),
        name,
    })
}

pub(crate) fn view_image(workspace: &Workspace, path: &str, tool: &str) -> ToolOutcome {
    match files::read_image(workspace, path) {
        Ok((media, data)) => image(media, data),
        Err(reason) => ToolOutcome::failed(ToolFailure::new(tool, reason)),
    }
}

/// Profiles render the same approved changes in their own output format.
pub(crate) fn apply_with(
    workspace: &Workspace,
    approve: &dyn Approve,
    arguments: &Map<String, Value>,
    render: impl FnOnce(&[patch::Change], std::time::Duration) -> String,
) -> ToolOutcome {
    use patch::ApplyError;
    let started = std::time::Instant::now();
    let input = arguments
        .get("input")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let changes = match patch::execute(workspace, input, approve) {
        Ok(changes) => changes,
        Err(reason) => {
            let message = match reason {
                ApplyError::Rejected(error) => output::refused(&error),
                ApplyError::Declined => output::DECLINED.into(),
                ApplyError::Permission(error) => format!("apply_patch failed: {error}"),
                ApplyError::Unavailable(reason) => reason,
                ApplyError::Changed => {
                    "Patch targets changed during approval. Read them again.".into()
                }
                ApplyError::Commit(error) => output::not_applied(&error, started.elapsed()),
            };
            return ToolOutcome::failed(ToolFailure::new("apply_patch", message));
        }
    };
    changes
        .iter()
        .flat_map(|change| patch::effects(workspace, change))
        .fold(
            ToolOutcome::ok(render(&changes, started.elapsed())),
            ToolOutcome::with_effect,
        )
}

/// Both the plain tools and Claude expose ripgrep-style flags.
pub(crate) fn grep_options(
    mut args: serde_json::Map<String, Value>,
) -> serde_json::Result<search::GrepOptions> {
    for (flag, key) in [
        ("-B", "before"),
        ("-A", "after"),
        ("-C", "context_lines"),
        ("-n", "line_numbers"),
        ("-i", "case_insensitive"),
        ("-o", "only_matching"),
        ("type", "file_type"),
    ] {
        if let Some(value) = args.remove(flag) {
            args.insert(key.into(), value);
        }
    }
    serde_json::from_value(Value::Object(args))
}

#[cfg(test)]
#[path = "tests/unit/grep_options.rs"]
mod tests;
