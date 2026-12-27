//! Claude Code's Bash tool on the harness's process runner: a command run
//! to completion, or detached with its output in a file and a notice when
//! it ends. Result texts follow what Claude Code sends back.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use runtime::{
    contracts::session::{MessageContent, MessageDirection, SessionMessage},
    engine::{Delivery, ToolContext, ToolFailure, ToolOutcome, sources},
};
use serde_json::{Map, Value};

use runtime::workspace::{Workspace, plain};
use syzygy_local_tools::{
    Approve,
    process::{self, Interpreter},
    shell::{Background, Command, Ended, Limit, Owner, Ran},
};

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const DEFAULT_BACKGROUND_TIMEOUT_MS: u64 = 600_000;
const MAX_BACKGROUND_TIMEOUT_MS: u64 = 7_200_000;
/// The most output the model reads from one stream.
const OUTPUT_LIMIT: usize = 30_000;

#[derive(Clone)]
pub(super) struct Bash {
    pub workspace: Workspace,
    /// Where detached commands write their output.
    pub tasks: PathBuf,
    pub processes: Arc<dyn syzygy_local_tools::shell::BatchShell>,
    pub permissions: runtime::engine::configuration::PermissionMode,
    pub approve: Arc<dyn Approve>,
}

fn failed(message: impl Into<String>) -> ToolOutcome {
    ToolOutcome::failed(ToolFailure::new("Bash", message))
}

fn timeout(arguments: &Map<String, Value>, default: u64, max: u64) -> Duration {
    let requested = arguments
        .get("timeout")
        .and_then(Value::as_f64)
        .filter(|ms| *ms > 0.0)
        .map_or(default, |ms| ms as u64);
    Duration::from_millis(requested.min(max))
}

/// What the model reads of a finished command: its output, and when it
/// failed, why.
fn result(ran: &Ran, limit: Duration) -> ToolOutcome {
    let output: Vec<&str> = [ran.stdout.trim_end(), ran.stderr.trim_end()]
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect();
    let output = output.join("\n");
    let outcome = if ran.timed_out {
        let mut text = format!("Exit code 143\nCommand timed out after {}", seconds(limit));
        if !output.is_empty() {
            text = format!("{output}\n{text}");
        }
        failed(text)
    } else {
        match ran.code {
            Some(0) if output.is_empty() => ToolOutcome::ok("(Bash completed with no output)"),
            Some(0) => ToolOutcome::ok(output),
            Some(code) if output.is_empty() => failed(format!("Exit code {code}")),
            Some(code) => failed(format!("Exit code {code}\n{output}")),
            None => failed(format!(
                "The command was stopped before it exited\n{output}"
            )),
        }
    };
    outcome.with_effect(ran.effect())
}

fn seconds(duration: Duration) -> String {
    if duration.subsec_millis() != 0 {
        return format!("{}ms", duration.as_millis());
    }
    let total = duration.as_secs();
    match (total / 60, total % 60) {
        (0, seconds) => format!("{seconds}s"),
        (minutes, 0) => format!("{minutes}m"),
        (minutes, seconds) => format!("{minutes}m {seconds}s"),
    }
}

/// The notice that wakes the conversation when a detached command ends.
fn notice(ended: &Ended, call: &str, output: &Path, description: &str) -> (String, String) {
    let (status, summary) = match (ended.timed_out, ended.code) {
        (true, _) => ("killed", "was stopped at its time limit".to_owned()),
        (false, Some(0)) => ("completed", "completed (exit code 0)".to_owned()),
        (false, Some(code)) => ("failed", format!("failed with exit code {code}")),
        (false, None) => ("failed", "was stopped before it exited".to_owned()),
    };
    let summary = format!("Background command \"{description}\" {summary}");
    let text = format!(
        "A background task ended. This notice comes from the harness, not from the user.\n\n<task-notification>\n<task-id>{}</task-id>\n<tool-use-id>{call}</tool-use-id>\n<output-file>{}</output-file>\n<status>{status}</status>\n<summary>{summary}</summary>\n</task-notification>",
        ended.id,
        output.display()
    );
    (text, format!("{status} · {description}"))
}

fn deliver(owner: &Owner, id: &str, text: String, data: Value) {
    let message =
        MessageContent::new(text, sources::TOOL, None, None, Vec::new()).and_then(|content| {
            SessionMessage::new(
                format!("task-notification-{id}"),
                MessageDirection::Instruction,
                Arc::new(content),
                0,
            )
        });
    if let Ok(message) = message {
        // A conversation removed meanwhile has no one left to tell.
        let _ = owner.engine.deliver(
            &owner.conversation,
            Delivery::new(message, sources::TOOL).data(data),
        );
    }
}

impl Bash {
    pub(super) fn call(
        &self,
        context: &ToolContext,
        arguments: &Map<String, Value>,
    ) -> ToolOutcome {
        let monitor = context.tool == "Monitor";
        let socket = match arguments.get("ws") {
            Some(ws) if monitor && !arguments.contains_key("command") => {
                match serde_json::from_value::<syzygy_local_tools::shell::WebSocket>(ws.clone()) {
                    Ok(socket) => Some(socket),
                    Err(e) => return failed(e.to_string()),
                }
            }
            Some(_) => return failed("Specify either command or ws."),
            None => None,
        };
        let display;
        let command = if let Some(ws) = &socket {
            display = format!("Monitor WebSocket {}", ws.url);
            display.as_str()
        } else {
            arguments
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default()
        };
        if command.trim().is_empty() {
            return failed("<tool_use_error>The command is empty.</tool_use_error>");
        }
        let background = monitor
            || arguments
                .get("run_in_background")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let cwd = super::state::cwd(context, &self.workspace);
        let report = if !background && context.agent.is_none() {
            match tempfile::NamedTempFile::new() {
                Ok(f) => Some(f),
                Err(e) => return failed(e.to_string()),
            }
        } else {
            None
        };
        let wrapped;
        let line = if let Some(file) = &report {
            // Bash reports its actual final directory, including compound commands.
            let path = file
                .path()
                .to_string_lossy()
                .replace('\\', "/")
                .replace('\'', "'\\''");
            let pwd = if cfg!(windows) { "pwd -W" } else { "pwd -P" };
            wrapped = format!(
                "__syzygy_cwd() {{ {pwd} > '{path}'; }}\ntrap __syzygy_cwd EXIT\n{command}"
            );
            &wrapped
        } else {
            command
        };
        let argv = if socket.is_some() {
            Vec::new()
        } else {
            match Interpreter::bash() {
                Ok(shell) => shell.argv(line, false),
                Err(error) => return failed(error.to_string()),
            }
        };
        match syzygy_local_tools::approve::program(self.approve.as_ref(), &cwd, &argv, command) {
            Ok(true) => {}
            Ok(false) => return failed("The user declined this command, so it did not run."),
            Err(error) => return failed(format!("The command could not be approved: {error}")),
        }
        let (default, max) = if monitor {
            (300_000, 600_000)
        } else if background {
            (DEFAULT_BACKGROUND_TIMEOUT_MS, MAX_BACKGROUND_TIMEOUT_MS)
        } else {
            (DEFAULT_TIMEOUT_MS, MAX_TIMEOUT_MS)
        };
        let limit = timeout(arguments, default, max);
        let cmd = Command {
            argv,
            cwd,
            permissions: self.permissions,
            limit: Limit {
                duration: limit,
                bytes: OUTPUT_LIMIT,
            },
        };
        if !background {
            return match self.processes.run(&cmd) {
                Ok(ran) => {
                    let outcome = result(&ran, limit);
                    if ran.code == Some(0)
                        && !ran.timed_out
                        && let Some(file) = report
                    {
                        super::state::save_cwd(
                            context,
                            &self.workspace,
                            &cmd.cwd,
                            file.path(),
                            outcome,
                        )
                    } else {
                        outcome
                    }
                }
                Err(error) => failed(error),
            };
        }
        let id = process::random_id(9, b"0123456789abcdefghijklmnopqrstuvwxyz");
        if let Err(error) = std::fs::create_dir_all(&self.tasks) {
            return failed(format!("The output directory could not be made: {error}"));
        }
        let output = plain(&self.tasks).join(format!("{id}.output"));
        let owner = Owner {
            engine: context.engine.clone(),
            conversation: context.conversation.clone(),
        };
        let description = arguments
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or(command)
            .to_owned();
        let (notify, call, file) = (owner.clone(), context.call_id.clone(), output.clone());
        let on_line = monitor.then(|| {
            let call = call.clone();
            let (owner,id,description) = (owner.clone(),id.clone(),super::delegation::escape(&description));
            let mut number = 0u64;
            Box::new(move |line:String| {
                number+=1;
                let text=format!("{}\n\n<task-notification>\n<task-id>{id}</task-id>\n<summary>{description}</summary>\n<result>{}</result>\n</task-notification>\n</system-reminder>",include_str!("notice.md"),super::delegation::escape(&line));
                let event = format!("{id}-{number}");
                deliver(&owner, &event, text, serde_json::json!({"monitor_event":event,"tool_call_id":call,"summary":description}));
            }) as Box<dyn FnMut(String)+Send>
        });
        let task = Background {
            socket,
            on_line,
            job: id.clone(),
            output: output.clone(),
            ended: Box::new(move |ended| {
                let (text, summary) = notice(&ended, &call, &file, &description);
                deliver(
                    &notify,
                    &ended.id,
                    text,
                    serde_json::json!({"job_wakeup":ended.id,"tool_call_id":call,"summary":summary}),
                )
            }),
        };
        match self.processes.background(&cmd, owner, task) {
            Ok(()) if monitor => {
                let time = if limit.as_secs().is_multiple_of(60) {
                    format!("{}m", limit.as_secs() / 60)
                } else {
                    format!("{}s", limit.as_secs())
                };
                ToolOutcome::ok(format!(
                    "Monitor started (task {id}, expires in {time} unless the source ends first; you get one notice at expiry — re-arm if you still need the watch). You will be notified on each event. Keep working — do not poll or sleep. Events may arrive while you are waiting for the user — an event is not their reply."
                ))
            }
            Ok(()) => ToolOutcome::ok(format!(
                "Command running in background with ID: {id}. Output is being written to: {}. You will be notified when it completes. To check interim output, use Read on that file path.",
                output.display()
            )),
            Err(error) => failed(error),
        }
    }
}
