//! `exec_command` and `write_stdin`: Codex's unified exec, run on the
//! harness's process runner. Wording, limits and output format follow
//! codex-rs 0.179 (`core/src/tools/handlers/shell_spec.rs`,
//! `core/src/unified_exec`, `utils/output-truncation`).

use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use runtime::{
    engine::{Tool, ToolContext, ToolError, ToolFailure, ToolOutcome, ToolSpec},
    tools::Operation,
};
use serde_json::{Map, Value, json};

use runtime::workspace::{Workspace, plain};
use syzygy_local_tools::{
    Approve,
    process::{self, Interpreter},
    shell::{Command, Limit, Owner, Polled},
};

const MIN_YIELD_TIME_MS: u64 = 250;
const WINDOWS_INITIAL_EXEC_YIELD_TIME_FLOOR_MS: u64 = 10_000;
const MIN_EMPTY_YIELD_TIME_MS: u64 = 5_000;
const MAX_YIELD_TIME_MS: u64 = 30_000;
const MAX_BACKGROUND_TERMINAL_TIMEOUT_MS: u64 = 300_000;
const DEFAULT_EXEC_YIELD_TIME_MS: u64 = 10_000;
const DEFAULT_WRITE_STDIN_YIELD_TIME_MS: u64 = 250;
const DEFAULT_MAX_OUTPUT_TOKENS: usize = 10_000;
const OUTPUT_MAX_BYTES: usize = 1024 * 1024;
const APPROX_BYTES_PER_TOKEN: usize = 4;

/// `exec_command` and `write_stdin` over one workspace, shell, approver
/// and set of running processes.
#[derive(Clone)]
pub struct Exec {
    workspace: Workspace,
    shell: Interpreter,
    processes: Arc<dyn syzygy_local_tools::shell::InteractiveSessions>,
    pub permissions: runtime::engine::configuration::PermissionMode,
    approve: Arc<dyn Approve>,
    /// The model's own output budget, in tokens.
    truncation: usize,
    /// Whether a script reads the results rather than the model.
    nested: bool,
}

fn max_output_tokens_schema(nested: bool) -> Value {
    json!({
        "type": "number",
        "description": if nested {
            "Output token budget. If omitted, return all captured output up to policy limits."
        } else {
            "Output token budget. Defaults to 10000 tokens; larger requests may be capped by policy."
        }
    })
}

/// What `exec_command` and `write_stdin` return to a script.
pub(super) fn output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "chunk_id": {
                "type": "string",
                "description": "Chunk identifier included when the response reports one."
            },
            "wall_time_seconds": {
                "type": "number",
                "description": "Elapsed wall time spent waiting for output in seconds."
            },
            "exit_code": {
                "type": "number",
                "description": "Process exit code when the command finished during this call."
            },
            "session_id": {
                "type": "number",
                "description": "Session identifier to pass to write_stdin when the process is still running."
            },
            "original_token_count": {
                "type": "number",
                "description": "Approximate token count before output truncation."
            },
            "output": {
                "type": "string",
                "description": "Command output text, possibly truncated."
            }
        },
        "required": ["wall_time_seconds", "output"],
        "additionalProperties": false
    })
}

pub(super) fn exec_command_spec(shell: &Interpreter, nested: bool) -> ToolSpec {
    let windows = cfg!(windows);
    let yield_time = if windows {
        "Maximum time to wait before returning a session ID for a still-running command. Commands that finish sooner return immediately. For ordinary commands, omit this parameter to use the 10000 ms default. Effective range on Windows is 10000-30000 ms."
    } else {
        "Wait before yielding output. Defaults to 10000 ms; effective range is 250-30000 ms."
    };
    let login = if matches!(shell, Interpreter::PowerShell(_)) {
        "Login-shell startup. In PowerShell, false skips profiles. Keep them enabled for profile-defined commands, even unattended. Omit to inherit."
    } else {
        "Request login-shell startup. Omit to inherit."
    };
    let mut description =
        "Runs a command in a PTY, returning output or a session ID for ongoing interaction."
            .to_owned();
    if windows {
        description.push_str("\n\n");
        description.push_str(WINDOWS_SHELL_GUIDANCE);
    }
    ToolSpec {
        name: "exec_command".into(),
        description,
        parameters: json!({
            "type": "object",
            "properties": {
                "cmd": {"type": "string", "description": "Shell command to execute."},
                "justification": {
                    "type": "string",
                    "description": "User-facing approval question for `require_escalated`; omit otherwise."
                },
                "login": {"type": "boolean", "description": login},
                "max_output_tokens": max_output_tokens_schema(nested),
                "prefix_rule": {
                    "type": "array",
                    "description": "Reusable approval prefix for `cmd`, only with `sandbox_permissions: \"require_escalated\"`; for example [\"git\", \"pull\"].",
                    "items": {"type": "string"}
                },
                "sandbox_permissions": {
                    "type": "string",
                    "description": "Per-command sandbox override. Defaults to `use_default`; use `require_escalated` for unsandboxed execution.",
                    "enum": ["use_default", "require_escalated"]
                },
                "shell": {
                    "type": "string",
                    "description": "Shell binary to launch. Defaults to the user's default shell."
                },
                "tty": {
                    "type": "boolean",
                    "description": "True allocates a PTY for the command; false or omitted uses plain pipes."
                },
                "workdir": {
                    "type": "string",
                    "description": "Working directory for the command. Defaults to the turn cwd."
                },
                "yield_time_ms": {"type": "number", "description": yield_time}
            },
            "required": ["cmd"],
            "additionalProperties": false
        }),
        operation: Operation::Execute,
        strict: false,
    }
}

pub(super) fn write_stdin_spec(nested: bool) -> ToolSpec {
    ToolSpec {
        name: "write_stdin".into(),
        description:
            "Writes characters to an existing unified exec session and returns recent output."
                .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "chars": {
                    "type": "string",
                    "description": "Bytes to write to stdin. Defaults to empty, which polls without writing."
                },
                "max_output_tokens": max_output_tokens_schema(nested),
                "session_id": {
                    "type": "number",
                    "description": "Identifier of the running unified exec session."
                },
                "yield_time_ms": {
                    "type": "number",
                    "description": "Wait before yielding output. Non-empty writes default to 250 ms and cap at 30000 ms; empty polls wait 5000-300000 ms by default."
                }
            },
            "required": ["session_id"],
            "additionalProperties": false
        }),
        operation: Operation::Execute,
        strict: false,
    }
}

const WINDOWS_SHELL_GUIDANCE: &str = r#"Windows safety rules:
- Do not compose destructive filesystem commands across shells. Do not enumerate paths in PowerShell and then pass them to `cmd /c`, batch builtins, or another shell for deletion or moving. Use one shell end-to-end, prefer native PowerShell cmdlets such as `Remove-Item` / `Move-Item` with `-LiteralPath`, and avoid string-built shell commands for file operations.
- Before any recursive delete or move on Windows, verify the resolved absolute target paths stay within the intended workspace or explicitly named target directory. Never issue a recursive delete or move against a computed path if the final target has not been checked.
- When using `Start-Process` to launch a background helper or service, pass `-WindowStyle Hidden` unless the user explicitly asked for a visible interactive window. Use visible windows only for interactive tools the user needs to see or control."#;

fn string<'a>(arguments: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    arguments.get(key).and_then(Value::as_str)
}

fn number(arguments: &Map<String, Value>, key: &str) -> Option<u64> {
    arguments.get(key).and_then(|value| {
        value
            .as_u64()
            .or_else(|| value.as_f64().filter(|n| *n >= 0.0).map(|n| n as u64))
            .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
    })
}

fn clamp_yield_time(yield_time_ms: u64) -> u64 {
    let floored = if cfg!(windows) {
        yield_time_ms.max(WINDOWS_INITIAL_EXEC_YIELD_TIME_FLOOR_MS)
    } else {
        yield_time_ms
    };
    floored.clamp(MIN_YIELD_TIME_MS, MAX_YIELD_TIME_MS)
}

/// The shell a model names, kept when it is the session's own kind.
fn requested_shell(session: &Interpreter, requested: Option<&str>) -> Interpreter {
    let Some(requested) = requested.filter(|text| !text.trim().is_empty()) else {
        return session.clone();
    };
    let path = PathBuf::from(requested);
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let powershell = matches!(stem.as_str(), "powershell" | "pwsh");
    match session {
        Interpreter::PowerShell(_) if powershell => session.clone(),
        Interpreter::Posix(_) if !powershell && stem != "cmd" => session.clone(),
        _ if powershell => Interpreter::PowerShell(path),
        _ => Interpreter::Posix(path),
    }
}

/// Approximate tokens: one per four bytes, rounded up.
pub fn approx_token_count(text: &str) -> usize {
    text.len().div_ceil(APPROX_BYTES_PER_TOKEN)
}

/// `text` cut to `tokens` from its middle, with Codex's warning and marker.
pub fn truncate(text: &str, tokens: usize) -> String {
    if text.len() <= tokens.saturating_mul(APPROX_BYTES_PER_TOKEN) {
        return text.to_owned();
    }
    format!(
        "Warning: truncated output (original token count: {})\nTotal output lines: {}\n\n{}",
        approx_token_count(text),
        text.lines().count(),
        truncate_middle(text, tokens)
    )
}

/// `text` cut to `tokens` from its middle, with Codex's marker alone.
pub(crate) fn truncate_middle(text: &str, tokens: usize) -> String {
    let max_bytes = tokens.saturating_mul(APPROX_BYTES_PER_TOKEN);
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let left = max_bytes / 2;
    let right = max_bytes - left;
    let start = text.floor_char_boundary(left);
    let end = text.ceil_char_boundary(text.len() - right);
    let removed = (text.len() - max_bytes).div_ceil(APPROX_BYTES_PER_TOKEN);
    format!(
        "{}…{removed} tokens truncated…{}",
        &text[..start],
        &text[end..]
    )
}

fn chunk_id() -> String {
    process::random_id(6, b"0123456789abcdef")
}

/// The result text: Codex's header, then the output.
fn render(polled: &Polled, session: Option<&str>, wall: Duration, tokens: usize) -> String {
    let mut sections = vec![
        format!("Chunk ID: {}", chunk_id()),
        format!("Wall time: {:.4} seconds", wall.as_secs_f64()),
    ];
    if let Some(code) = polled.code.filter(|_| !polled.running) {
        sections.push(format!("Process exited with code {code}"));
    }
    if let Some(session) = session.filter(|_| polled.running) {
        sections.push(format!("Process running with session ID {session}"));
    }
    sections.push(format!(
        "Original token count: {}",
        approx_token_count(&polled.output)
    ));
    sections.push("Output:".into());
    format!(
        "{}\n{}",
        sections.join("\n"),
        truncate(&polled.output, tokens)
    )
}

/// The result as a script reads it, in the shape of [`output_schema`]. The
/// output is whole unless the call sets a budget.
fn structured(
    polled: &Polled,
    session: Option<&str>,
    wall: Duration,
    tokens: Option<usize>,
) -> Map<String, Value> {
    // Scripts print results whole, so the fields keep Codex's order.
    let mut result = Map::from_iter([
        ("chunk_id".into(), json!(chunk_id())),
        ("wall_time_seconds".into(), json!(wall.as_secs_f64())),
    ]);
    if let Some(code) = polled.code.filter(|_| !polled.running) {
        result.insert("exit_code".into(), json!(code));
    }
    if let Some(session) = session
        .filter(|_| polled.running)
        .and_then(|session| session.parse::<u64>().ok())
    {
        result.insert("session_id".into(), json!(session));
    }
    result.insert(
        "original_token_count".into(),
        json!(approx_token_count(&polled.output)),
    );
    let output = match tokens {
        Some(tokens) => truncate(&polled.output, tokens),
        None => polled.output.clone(),
    };
    result.insert("output".into(), output.into());
    result
}

impl Exec {
    pub fn new(setup: &super::Setup) -> Self {
        Self::with(setup, false)
    }

    /// The tools for a script to call: they return Codex's structured
    /// results in place of its text.
    pub(super) fn nested(setup: &super::Setup) -> Self {
        Self::with(setup, true)
    }

    fn with(setup: &super::Setup, nested: bool) -> Self {
        Self {
            workspace: setup.workspace.clone(),
            shell: setup.shell.clone(),
            processes: setup.processes.clone(),
            permissions: setup.permissions,
            approve: Arc::clone(&setup.approve),
            truncation: super::TRUNCATION_TOKENS,
            nested,
        }
    }

    /// The call's result, for the model or for a script.
    fn answer(
        &self,
        polled: &Polled,
        session: Option<&str>,
        wall: Duration,
        arguments: &Map<String, Value>,
    ) -> ToolOutcome {
        let outcome = if self.nested {
            let tokens = number(arguments, "max_output_tokens").map(|tokens| tokens as usize);
            ToolOutcome::ok("").with_result(structured(polled, session, wall, tokens))
        } else {
            ToolOutcome::ok(render(polled, session, wall, self.tokens(arguments)))
        };
        match &polled.ran {
            Some(ran) => outcome.with_effect(ran.effect()),
            None => outcome,
        }
    }

    fn tokens(&self, arguments: &Map<String, Value>) -> usize {
        let requested = number(arguments, "max_output_tokens")
            .map_or(DEFAULT_MAX_OUTPUT_TOKENS, |tokens| tokens as usize);
        requested.min(self.truncation)
    }

    /// Run a command, and keep it as a session if it outlives its wait.
    pub fn exec_command(
        &self,
        context: &ToolContext,
        arguments: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError> {
        let started = Instant::now();
        let cmd = string(arguments, "cmd").unwrap_or_default();
        if cmd.trim().is_empty() {
            return Ok(failed("exec_command failed: `cmd` is empty"));
        }
        let cwd = match string(arguments, "workdir").filter(|dir| !dir.trim().is_empty()) {
            Some(workdir) => match self.workspace.resolve(workdir) {
                Ok(cwd) => plain(&cwd),
                Err(error) => return Ok(failed(format!("exec_command failed: {error}"))),
            },
            None => plain(self.workspace.root()),
        };
        let shell = requested_shell(&self.shell, string(arguments, "shell"));
        let login = arguments
            .get("login")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let argv = shell.argv(cmd, login);
        // Local commands already run with OS permissions. An escalation
        // request must still pass the same host gate, without silently
        // creating a durable prefix grant.
        let prompt = if string(arguments, "sandbox_permissions") == Some("require_escalated") {
            let justification =
                string(arguments, "justification").unwrap_or("Run with OS permissions");
            let prefix = arguments
                .get("prefix_rule")
                .map(|value| format!("\nRequested prefix (this call only): {value}"))
                .unwrap_or_default();
            format!("{justification}{prefix}\nCommand: {cmd}")
        } else {
            if arguments.contains_key("prefix_rule") {
                return Ok(failed("prefix_rule requires require_escalated"));
            }
            cmd.to_owned()
        };
        let approved =
            syzygy_local_tools::approve::program(self.approve.as_ref(), &cwd, &argv, &prompt)
                .map_err(|error| ToolError::new(error.to_string()))?;
        if !approved {
            return Ok(failed("exec command rejected by user"));
        }
        let yield_time = clamp_yield_time(
            number(arguments, "yield_time_ms").unwrap_or(DEFAULT_EXEC_YIELD_TIME_MS),
        );
        let cmd = Command {
            argv,
            cwd,
            permissions: self.permissions,
            limit: Limit {
                duration: Duration::from_millis(yield_time),
                bytes: OUTPUT_MAX_BYTES,
            },
        };
        let owner = owner(context);
        let opened = if arguments.get("tty") == Some(&Value::Bool(true)) {
            self.processes.open_pty(&cmd, &owner)
        } else {
            self.processes.open(&cmd, &owner)
        };
        let (session, polled) = match opened {
            Ok(opened) => opened,
            Err(error) => return Ok(failed(format!("exec_command failed: {error}"))),
        };
        Ok(self.answer(&polled, session.as_deref(), started.elapsed(), arguments))
    }

    /// Write to a session and read what it printed since.
    pub fn write_stdin(
        &self,
        context: &ToolContext,
        arguments: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError> {
        let started = Instant::now();
        let Some(session) = number(arguments, "session_id") else {
            return Ok(failed(
                "failed to parse function arguments: missing field `session_id`",
            ));
        };
        let session = session.to_string();
        let chars = string(arguments, "chars").unwrap_or_default();
        let requested = number(arguments, "yield_time_ms")
            .unwrap_or(DEFAULT_WRITE_STDIN_YIELD_TIME_MS)
            .max(MIN_YIELD_TIME_MS);
        let yield_time = if chars.is_empty() {
            requested.clamp(MIN_EMPTY_YIELD_TIME_MS, MAX_BACKGROUND_TERMINAL_TIMEOUT_MS)
        } else {
            requested.min(MAX_YIELD_TIME_MS)
        };
        if !chars.is_empty()
            && self.permissions == runtime::engine::configuration::PermissionMode::ReadOnly
        {
            return Ok(failed("read-only"));
        }
        if !chars.is_empty()
            && !syzygy_local_tools::approve::command(
                self.approve.as_ref(),
                self.workspace.root(),
                &format!("Input to session {session}: {}", json!(chars)),
            )
            .map_err(|e| ToolError::new(e.to_string()))?
        {
            return Ok(failed("session input rejected by user"));
        }
        let wait = Duration::from_millis(yield_time);
        let polled = match self.processes.poll(&owner(context), &session, chars, wait) {
            Ok(polled) => polled,
            Err(error) => return Ok(failed(format!("write_stdin failed: {error}"))),
        };
        Ok(self.answer(&polled, Some(&session), started.elapsed(), arguments))
    }
}

fn owner(context: &ToolContext) -> Owner {
    Owner {
        engine: context.engine.clone(),
        conversation: context.conversation.clone(),
    }
}

fn failed(message: impl Into<String>) -> ToolOutcome {
    ToolOutcome::failed(ToolFailure::new("exec", message))
}

/// One of [`Exec`]'s tools.
pub(super) type Call =
    fn(&Exec, &ToolContext, &Map<String, Value>) -> Result<ToolOutcome, ToolError>;

/// A tool that runs `call` on a shared [`Exec`].
pub(super) fn tool(exec: &Exec, call: Call) -> impl Tool + 'static {
    let exec = exec.clone();
    move |context: &ToolContext, arguments: &Map<String, Value>| call(&exec, context, arguments)
}
