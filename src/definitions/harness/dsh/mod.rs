//! DSH headless declarations use shared operations with their own result text.
use runtime::engine::{
    Tool, ToolContext, ToolError, ToolFailure, ToolOutcome, configuration::PermissionMode,
};
use runtime::workspace::{Workspace, plain};
use serde_json::{Map, Value};
use std::{path::PathBuf, sync::Arc, time::Duration};
use syzygy_local_tools::{Approve, process, shell};

pub(super) struct PowerShell {
    pub workspace: Workspace,
    pub tasks: PathBuf,
    pub approve: Arc<dyn Approve>,
    pub shell: Arc<dyn syzygy_local_tools::shell::BatchShell>,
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
        let argv = process::Interpreter::PowerShell("pwsh".into()).argv(command, false);
        if !syzygy_local_tools::approve::program(self.approve.as_ref(), &cwd, &argv, command)
            .map_err(|e| e.to_string())?
        {
            return Ok(ToolOutcome::failed(ToolFailure::new(
                "pwsh",
                "Command denied",
            )));
        }
        let duration = Duration::from_millis(
            args.get("timeoutMs")
                .and_then(Value::as_u64)
                .unwrap_or(120000)
                .clamp(1, 3600000),
        );
        let cmd = shell::Command {
            argv,
            cwd,
            permissions: self.permissions,
            limit: shell::Limit {
                duration,
                bytes: 512 * 1024,
            },
        };
        if args.get("run_in_background") == Some(&Value::Bool(true)) {
            let job = process::random_id(16, b"0123456789abcdef");
            let output = self.tasks.join(format!("{job}.output"));
            let owner = shell::Owner {
                engine: ctx.engine.clone(),
                conversation: ctx.conversation.clone(),
            };
            let (call, label) = (ctx.call_id.clone(), command.to_owned());
            let task = shell::Background {
                socket: None,
                on_line: None,
                job: job.clone(),
                output: output.clone(),
                ended: Box::new(move |ended| shell::Notice {
                    call: Some(call),
                    ..shell::Notice::plain(ended, &label)
                }),
            };
            self.shell.background(&cmd, owner, task)?;
            return Ok(ToolOutcome::ok(format!(
                "Background job {job}\nOutput: {}",
                output.display()
            )));
        }
        let ran = self.shell.run(&cmd)?;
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
