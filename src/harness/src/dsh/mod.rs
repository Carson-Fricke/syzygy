//! DSH headless declarations use shared operations with their own result text.
use crate::{Approval, Approve, Shell, Workspace, process, shell, workspace::plain};
use runtime::engine::{
    Tool, ToolContext, ToolError, ToolFailure, ToolOutcome, configuration::PermissionMode,
};
use serde_json::{Map, Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};

pub(super) struct FileTool {
    pub workspace: Workspace,
    pub name: String,
    pub handler: Arc<dyn Tool>,
}
impl Tool for FileTool {
    fn call(&self, ctx: &ToolContext, args: &Map<String, Value>) -> Result<ToolOutcome, ToolError> {
        let mut a = args.clone();
        let path = |name: &str| -> Result<String, String> {
            Ok(
                plain(&self.workspace.resolve(name).map_err(|e| e.to_string())?)
                    .display()
                    .to_string(),
            )
        };
        let mut file = None;
        if let Some(name) = args.get("file_path").and_then(Value::as_str) {
            let absolute: String = path(name)?;
            if self.name == "read_image" {
                a.remove("file_path");
                a.insert("path".into(), json!(absolute));
            } else {
                a.insert("file_path".into(), json!(absolute));
            }
            file = Some(absolute)
        }
        if self.name == "grep" {
            if let Some(value) = a.remove("include") {
                a.insert("glob".into(), value);
            }
            a.insert("output_mode".into(), json!("content"));
        }
        let mut result = self.handler.call(ctx, &a)?;
        if !result.ok {
            return Ok(result);
        }
        match self.name.as_str() {
            "write" | "read" if file.is_some() && result.parts.is_empty() => {
                let content = if self.name == "write" {
                    if result.text.starts_with("File created") {
                        "Created file".into()
                    } else {
                        "Updated file".into()
                    }
                } else {
                    let mut lines = result
                        .text
                        .lines()
                        .map(|s| s.replacen('\t', ": ", 1))
                        .collect::<Vec<_>>();
                    if lines.last().is_some_and(|line| line.ends_with(": ")) {
                        lines.pop();
                    }
                    let count = lines
                        .last()
                        .and_then(|l| l.split_once(": "))
                        .and_then(|(n, _)| n.trim().parse::<usize>().ok())
                        .unwrap_or_default();
                    let end = if lines.len() as u64
                        >= args.get("limit").and_then(Value::as_u64).unwrap_or(2000)
                    {
                        format!("(Showing lines through {count})")
                    } else {
                        format!("(End of file - total {count} lines)")
                    };
                    format!("{}\n\n{end}", lines.join("\n"))
                };
                result.text = format!(
                    "<path>{}</path>\n<type>file</type>\n<content>\n{content}\n</content>",
                    file.unwrap()
                );
            }
            "grep" => result.text = matches_text(&result.text),
            "apply_patch" => {
                let mut out = vec![];
                let text = result
                    .text
                    .split_once("\nOutput:\n")
                    .map_or(result.text.as_str(), |(_, body)| body);
                for line in text.lines() {
                    if let Some((kind, name)) = line.split_once(' ')
                        && matches!(kind, "A" | "M" | "D")
                    {
                        out.push(format!("{kind} {}", path(name)?));
                    } else {
                        out.push(line.to_owned())
                    }
                }
                result.text = out.join("\n")
            }
            _ => {}
        }
        Ok(result)
    }
}
fn matches_text(text: &str) -> String {
    let mut last = None;
    let mut count = 0;
    let mut body = String::new();
    for line in text.lines() {
        let mut parts = line.splitn(3, ':');
        if let (Some(file), Some(number), Some(content)) =
            (parts.next(), parts.next(), parts.next())
            && number.parse::<usize>().is_ok()
        {
            if last != Some(file) {
                body.push_str(&format!("\n\n{file}"));
                last = Some(file)
            }
            body.push_str(&format!("\nLine {number}: {content}"));
            count += 1
        } else {
            body.push_str(&format!("\n{line}"))
        }
    }
    if count == 0 {
        return text.to_string();
    }
    format!(
        "Found {count} match{}{body}",
        if count == 1 { "" } else { "es" }
    )
}

pub(super) struct PowerShell {
    pub workspace: Workspace,
    pub tasks: PathBuf,
    pub approve: Arc<dyn Approve>,
    pub shell: Arc<dyn Shell>,
    pub permissions: PermissionMode,
}
impl Tool for PowerShell {
    fn call(&self, ctx: &ToolContext, args: &Map<String, Value>) -> Result<ToolOutcome, ToolError> {
        let command = args
            .get("command")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or("missing command")?;
        let cwd = plain(
            &self
                .workspace
                .resolve(args.get("workdir").and_then(Value::as_str).unwrap_or("."))
                .map_err(|e| e.to_string())?,
        );
        if !self
            .approve
            .approve(Approval::Command {
                directory: &cwd,
                command,
            })
            .map_err(|e| e.to_string())?
        {
            return Ok(ToolOutcome::failed(ToolFailure::new(
                "pwsh",
                "Command denied",
            )));
        }
        let argv = process::Shell::PowerShell("pwsh".into()).argv(command, false);
        let duration = Duration::from_millis(
            args.get("timeoutMs")
                .and_then(Value::as_u64)
                .unwrap_or(120000)
                .clamp(1, 3600000),
        );
        let limit = || shell::Limit {
            duration,
            bytes: 512 * 1024,
        };
        let mut cmd = shell::Command {
            argv,
            cwd,
            permissions: self.permissions,
            limit: limit(),
            background: None,
        };
        if args.get("run_in_background") == Some(&Value::Bool(true)) {
            let job = process::random_id(16, b"0123456789abcdef");
            std::fs::create_dir_all(&self.tasks).map_err(|e| e.to_string())?;
            let output = self.tasks.join(format!("{job}.output"));
            cmd.background = Some(shell::Background {
                job: job.clone(),
                output: output.clone(),
                ended: Arc::new(|_| {}),
            });
            self.shell.start(
                &cmd,
                shell::Owner {
                    engine: ctx.engine.clone(),
                    conversation: ctx.conversation.clone(),
                },
            )?;
            return Ok(ToolOutcome::ok(format!(
                "Background job {job}\nOutput: {}",
                output.display()
            )));
        }
        let ran = self.shell.run(&cmd, limit()).map_err(|e| e.to_string())?;
        let mut text = ran.stdout.clone();
        if !ran.stderr.is_empty() {
            text.push_str(&format!("[stderr]\n{}", ran.stderr))
        }
        let mut result = ToolOutcome::ok(text).with_effect(ran.effect());
        if ran.timed_out {
            result.ok = false;
            result.text.push_str("\nCommand timed out")
        } else if let Some(code) = ran.code
            && code != 0
        {
            result.ok = false;
            result.text.push_str(&format!("\nExit code: {code}"))
        }
        Ok(result)
    }
}
