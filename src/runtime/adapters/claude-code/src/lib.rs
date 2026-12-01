//! Model provider backed by the user's signed-in Claude Code executable.
//! Claude Code owns subscription credentials and the Messages HTTP transport.
//! Syzygy accepts one completed response at a time and owns tool dispatch.

mod catalog;
mod history;
mod stream;

use std::{
    fmt::Display,
    io::{self, BufReader, Seek, Write},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use syzygy_runtime_contracts::model::{
    ModelItem, ModelReply, OutputDelta, Provider, ToolNamespace, validate_calls,
};

use catalog::Catalog;

fn invalid(message: impl Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

fn scope(status: &Value) -> io::Result<String> {
    if status["loggedIn"] != true || status["authMethod"] != "claude.ai" {
        return Err(invalid(
            "select your Claude subscription with `claude auth login`",
        ));
    }
    let email = status["email"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| invalid("Claude Code did not report the signed-in account"))?;
    let org = status["orgId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("Claude Code did not report the signed-in organization"))?;
    let mut digest = Sha256::new();
    digest.update(b"syzygy:claude-code:account:v1\0");
    digest.update(serde_json::to_vec(&(org, email.trim().to_lowercase()))?);
    Ok(format!("{:x}", digest.finalize()))
}

fn launch_error(err: io::Error) -> io::Error {
    if err.kind() == io::ErrorKind::NotFound {
        return io::Error::new(
            err.kind(),
            "install the Claude Code executable and put `claude` on PATH",
        );
    }
    err
}

pub struct ClaudeCode {
    scope: String,
    model: String,
    catalog: Catalog,
    instructions: String,
    effort: Option<String>,
}

impl ClaudeCode {
    /// Non-secret, stable binding returned by the CLI for the current Claude account.
    pub fn subscription_scope() -> io::Result<String> {
        let dir = tempfile::tempdir()?;
        let out = Command::new("claude")
            .args(["auth", "status"])
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(launch_error)?;
        if !out.status.success() {
            return Err(invalid(
                "Claude Code sign-in unavailable; run `claude auth login`",
            ));
        }
        scope(&serde_json::from_slice(&out.stdout)?)
    }

    /// Verify the binding before the host resumes a turn or claims pending calls.
    pub fn new(
        connection: &str,
        model: &str,
        tools: &[ToolNamespace],
        instructions: &str,
        effort: Option<&str>,
    ) -> io::Result<Self> {
        if connection != Self::subscription_scope()? {
            return Err(invalid(
                "this chat belongs to a different Claude subscription account",
            ));
        }
        if model.trim().is_empty() {
            return Err(invalid("Claude Code requires a model"));
        }
        Ok(Self {
            scope: connection.into(),
            model: model.into(),
            catalog: Catalog::new(tools)?,
            instructions: instructions.into(),
            effort: effort.map(str::to_owned),
        })
    }
}

impl Provider for ClaudeCode {
    type Error = io::Error;

    fn respond(
        &mut self,
        history: &[ModelItem],
        emit: &mut dyn FnMut(OutputDelta),
    ) -> io::Result<ModelReply> {
        if self.scope != Self::subscription_scope()? {
            return Err(invalid("the signed-in Claude account changed"));
        }
        let mut command = Command::new("claude");
        let mut temp = tempfile::Builder::new();
        temp.prefix("syzygy-claude-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            temp.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = temp.tempdir()?;
        let input = self.input(history, dir.path())?;
        let mut stdin = tempfile::tempfile_in(dir.path())?;
        if let Some(prompt) = input.prompt {
            command.env_remove("CLAUDE_CODE_RESUME_INTERRUPTED_TURN");
            serde_json::to_writer(
                &mut stdin,
                &json!({"type":"user","message":prompt,
                "parent_tool_use_id":null,"session_id":"default","client_composed":true}),
            )?;
            stdin.write_all(b"\n")?;
            stdin.rewind()?;
        } else {
            command.env("CLAUDE_CODE_RESUME_INTERRUPTED_TURN", "1");
        }

        command.current_dir(dir.path()).args([
            "--print", "--input-format", "stream-json", "--output-format", "stream-json",
            "--verbose", "--include-partial-messages", "--max-turns", "1",
            "--no-session-persistence", "--tools", "", "--strict-mcp-config",
            "--disable-slash-commands", "--setting-sources", "user",
            "--settings", r#"{"disableAllHooks":true,"autoMemoryEnabled":false,"disableClaudeAiConnectors":true}"#,
            "--permission-mode", "dontAsk", "--model", &self.model,
        ]).arg("--mcp-config").arg(self.catalog.config().to_string())
          .env("ENABLE_TOOL_SEARCH", "false")
          .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
        if let Some(path) = input.transcript {
            command.arg("--resume").arg(path).arg("--fork-session");
        }
        if !input.system.is_empty() {
            let path = dir.path().join("instructions.txt");
            std::fs::write(&path, input.system)?;
            command.arg("--system-prompt-file").arg(path);
        }
        if let Some(effort) = &self.effort {
            command.arg("--effort").arg(effort);
        }
        let mut child = command
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(launch_error)?;
        let stdout = child.stdout.take().expect("piped stdout");
        // Close the child after one model response, on parser failure, or on timeout.
        let (done, stop) = mpsc::channel::<()>();
        let guard = thread::spawn(move || {
            let _ = stop.recv_timeout(Duration::from_secs(600));
            let _ = child.kill();
            let _ = child.wait();
        });
        let message = stream::message(BufReader::new(stdout), emit);
        drop(done);
        guard
            .join()
            .map_err(|_| io::Error::other("Claude Code subprocess cleanup failed"))?;
        let reply = self.reply(message?)?;
        let previous = history
            .iter()
            .filter_map(|item| match item {
                ModelItem::Assistant { reply, .. } => Some(&reply.calls),
                _ => None,
            })
            .flatten()
            .map(|call| call.call_id.as_str());
        validate_calls(&reply.calls, previous).map_err(invalid)?;
        Ok(reply)
    }
}

#[cfg(test)]
mod tests;
