//! Model provider backed by the user's signed-in Claude Code executable.
//! Claude Code owns subscription credentials and the Messages HTTP transport.
//! Syzygy accepts one completed response at a time and owns tool dispatch.

mod catalog;
mod history;
mod stream;

use std::{
    io::{self, Seek, Write},
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use syzygy_runtime_contracts::model::{
    Capabilities, FrameStream, ModelItem, Provider, ProviderError, ToolNamespace, checked_stream,
};
use tempfile::TempDir;

use catalog::Catalog;
use history::{Context, Input};
use stream::Response;

const PROVIDER: &str = "claude-code";
const CAPABILITIES: Capabilities = Capabilities {
    custom_tools: false,
};

fn scope(status: &Value) -> Result<String, ProviderError> {
    if status["loggedIn"] != true || status["authMethod"] != "claude.ai" {
        return Err(ProviderError::auth(
            "select your Claude subscription with `claude auth login`",
        ));
    }
    let email = status["email"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ProviderError::auth("Claude Code did not report the signed-in account"))?;
    let org = status["orgId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ProviderError::auth("Claude Code did not report the signed-in organization")
        })?;
    let account = json!([org, email.trim().to_lowercase()]).to_string();
    let mut digest = Sha256::new();
    digest.update(b"syzygy:claude-code:account:v1\0");
    digest.update(account.as_bytes());
    Ok(format!("{:x}", digest.finalize()))
}

/// The credential-free binding for the Claude account the CLI is signed in to.
fn subscription_scope() -> Result<String, ProviderError> {
    let dir = tempfile::tempdir().map_err(local)?;
    let out = Command::new("claude")
        .args(["auth", "status"])
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(launch_error)?;
    if !out.status.success() {
        return Err(ProviderError::auth(
            "Claude Code sign-in unavailable; run `claude auth login`",
        ));
    }
    let status = serde_json::from_slice(&out.stdout)
        .map_err(|_| ProviderError::invalid("Claude Code reported an unreadable sign-in"))?;
    scope(&status)
}

fn launch_error(error: io::Error) -> ProviderError {
    if error.kind() == io::ErrorKind::NotFound {
        ProviderError::auth("install the Claude Code executable and put `claude` on PATH")
    } else {
        ProviderError::transient(format!("could not start Claude Code: {error}"))
    }
}

/// A failure of the private files and processes that host one response.
fn local(error: io::Error) -> ProviderError {
    ProviderError::transient(format!("Claude Code session files: {error}"))
}

pub struct ClaudeCode {
    context: Arc<Context>,
    instructions: String,
    effort: Option<String>,
}

impl ClaudeCode {
    /// Bind to the Claude account that `claude auth status` reports.
    pub fn new(
        model: &str,
        tools: &[ToolNamespace],
        instructions: &str,
        effort: Option<&str>,
    ) -> Result<Self, ProviderError> {
        if model.trim().is_empty() {
            return Err(ProviderError::invalid("Claude Code requires a model"));
        }
        let provider = Self {
            context: Arc::new(Context {
                connection: subscription_scope()?,
                model: model.into(),
                catalog: Catalog::new(tools)?,
            }),
            instructions: instructions.into(),
            effort: effort.map(str::to_owned),
        };
        provider.capabilities().check(tools)?;
        Ok(provider)
    }

    /// One non-interactive, single-turn CLI run in a private directory.
    fn command(&self, input: Input, dir: &Path) -> Result<Command, ProviderError> {
        let mut command = Command::new("claude");
        let mut stdin = tempfile::tempfile_in(dir).map_err(local)?;
        if let Some(prompt) = input.prompt {
            command.env_remove("CLAUDE_CODE_RESUME_INTERRUPTED_TURN");
            let message = json!({"type":"user","message":prompt,
                "parent_tool_use_id":null,"session_id":"default","client_composed":true});
            writeln!(stdin, "{message}").map_err(local)?;
            stdin.rewind().map_err(local)?;
        } else {
            command.env("CLAUDE_CODE_RESUME_INTERRUPTED_TURN", "1");
        }
        let settings = r#"{"disableAllHooks":true,"autoMemoryEnabled":false,"disableClaudeAiConnectors":true}"#;
        command
            .current_dir(dir)
            .args(["--print", "--verbose", "--include-partial-messages"])
            .args([
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
            ])
            .args([
                "--max-turns",
                "1",
                "--no-session-persistence",
                "--tools",
                "",
            ])
            .args(["--strict-mcp-config", "--disable-slash-commands"])
            .args(["--setting-sources", "user", "--settings", settings])
            .args([
                "--permission-mode",
                "dontAsk",
                "--model",
                &self.context.model,
            ])
            .arg("--mcp-config")
            .arg(self.context.catalog.config().to_string())
            .env("ENABLE_TOOL_SEARCH", "false")
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
        if let Some(path) = input.transcript {
            command.arg("--resume").arg(path).arg("--fork-session");
        }
        if !input.system.is_empty() {
            let path = dir.join("instructions.txt");
            std::fs::write(&path, input.system).map_err(local)?;
            command.arg("--system-prompt-file").arg(path);
        }
        if let Some(effort) = &self.effort {
            command.arg("--effort").arg(effort);
        }
        command
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        Ok(command)
    }
}

impl Provider for ClaudeCode {
    fn connection(&self) -> &str {
        &self.context.connection
    }

    fn capabilities(&self) -> Capabilities {
        CAPABILITIES
    }

    fn stream(&mut self, history: &[ModelItem]) -> Result<FrameStream, ProviderError> {
        if subscription_scope()? != self.context.connection {
            return Err(ProviderError::auth("the signed-in Claude account changed"));
        }
        let dir = private_dir()?;
        let input = self.input(history, dir.path())?;
        let child = self
            .command(input, dir.path())?
            .spawn()
            .map_err(launch_error)?;
        let response = Response::start(child, dir, Arc::clone(&self.context))?;
        Ok(checked_stream(history, response))
    }
}

fn private_dir() -> Result<TempDir, ProviderError> {
    let mut temp = tempfile::Builder::new();
    temp.prefix("syzygy-claude-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.permissions(std::fs::Permissions::from_mode(0o700));
    }
    temp.tempdir().map_err(local)
}

#[cfg(test)]
#[path = "../tests/unit/provider.rs"]
mod tests;
