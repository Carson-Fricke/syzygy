//! The profile translates calls and reports. The engine owns admission,
//! child creation, correlation, settlement, cancellation and replay.
use runtime::{
    contracts::session::MessageContent,
    engine::{
        Certainty, DelegateTool, Delegation, ToolContext, ToolError, ToolFailure, ToolOutcome,
    },
};
use serde_json::{Map, Value};

/// Family choices pinned to the profile's catalog.
pub const MODELS: [(&str, &str); 4] = [
    ("opus", "claude-opus-5-5"),
    ("sonnet", "claude-sonnet-5-5"),
    ("haiku", "claude-haiku-5-5"),
    ("fable", "claude-fable-5-2"),
];

pub(crate) fn launch(
    context: &ToolContext,
    args: &Map<String, Value>,
    workspace: &runtime::workspace::Workspace,
    approve: &dyn syzygy_local_tools::Approve,
    tasks: &std::path::Path,
) -> Result<ToolOutcome, ToolError> {
    let string = |key: &str| args.get(key).and_then(Value::as_str);
    let checkout = || {
        super::worktree::create(
            context,
            workspace,
            approve,
            &super::worktree::random_name(),
            None,
        )
    };
    let isolate = match string("isolation") {
        None => None,
        Some("worktree") => Some(&checkout as &dyn Fn() -> Result<std::path::PathBuf, String>),
        Some("remote") => {
            let mut failure = ToolFailure::new(
                "denied",
                "Permission to use Agent with isolation:remote has been denied.",
            );
            failure.certainty = Some(Certainty::NotStarted);
            return Ok(ToolOutcome::failed(failure));
        }
        Some(mode) => {
            return Err(format!(
                "Isolation mode '{mode}' is unavailable. The task was not started."
            )
            .into());
        }
    };
    let fork = string("subagent_type") == Some("fork");
    if let Some(role) = string("subagent_type") {
        let saved = context.configuration().map_err(|e| e.to_string())?;
        let mut names = saved.last_request.ok_or("unrecorded delegation")?.delegates;
        if !names.iter().any(|n| n == role) {
            names.retain(|n| n != "fork");
            names.sort_by_key(|n| n.to_ascii_lowercase());
            let mut error = ToolFailure::new(
                "role",
                format!(
                    "Agent type '{role}' not found. Available agents: {}",
                    names.join(", ")
                ),
            );
            error.certainty = Some(Certainty::NotStarted);
            return Ok(ToolOutcome::failed(error));
        }
    }
    let model = string("model")
        .filter(|_| !fork)
        .map(|name| {
            MODELS
                .iter()
                .find(|(family, _)| *family == name)
                .map(|(_, id)| id.to_string())
                .ok_or("unknown agent model")
        })
        .transpose()?;
    let wait = args.get("run_in_background").and_then(Value::as_bool) == Some(false);
    let choices = Delegation {
        inherit_history: fork,
        data: Value::Null,
        isolate,
        model,
        wait,
        reasoning: string("effort").filter(|_| !fork).map(str::to_owned),
        description: string("description").map(str::to_owned),
    };
    let mut outcome = DelegateTool::launch(
        context,
        string("subagent_type").map(str::to_owned),
        string("prompt").ok_or("missing prompt")?,
        choices,
    )?;
    if let Some(failure) = &mut outcome.failure
        && failure.detail.get("code").and_then(Value::as_str) == Some("role")
        && let Some(role) = string("subagent_type")
    {
        let saved = context.configuration().map_err(|e| e.to_string())?;
        let mut names = saved.last_request.ok_or("unrecorded delegation")?.delegates;
        names.retain(|n| n != "fork");
        names.sort_by_key(|n| n.to_ascii_lowercase());
        failure.message = format!(
            "Agent type '{role}' not found. Available agents: {}",
            names.join(", ")
        );
        outcome.text.clone_from(&failure.message);
    }
    if let Some(p) = &mut outcome.pending {
        p.detail["report_format"] = "claude-code".into();
    }
    if !wait {
        receipt(&mut outcome, tasks)?;
    }
    Ok(outcome)
}

const OUTPUT_FILE: &str = "output_file";
pub fn report_path(wait: &runtime::engine::read::Awaiting) -> Option<std::path::PathBuf> {
    wait.detail.get(OUTPUT_FILE)?.as_str().map(Into::into)
}

fn receipt(outcome: &mut ToolOutcome, tasks: &std::path::Path) -> Result<(), ToolError> {
    let Some(pending) = &mut outcome.pending else {
        return Ok(());
    };
    let id = pending.handle.split('#').next().unwrap_or_default();
    let output = syzygy_local_tools::process::output::transcript(tasks, "agent-", ".output")
        .map_err(|e| format!("Cannot prepare agent transcript: {e}"))?
        .display()
        .to_string();
    pending.detail[OUTPUT_FILE] = output.clone().into();
    outcome.text = include_str!("receipt.md")
        .replace("{agent}", id)
        .replace("{output}", &output);
    Ok(())
}

pub(super) fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn opening(sender: &str) -> String {
    format!("<teammate-message teammate_id=\"{}\">\n", escape(sender))
}
const CLOSING: &str = "\n</teammate-message>";

/// What `sender` wrote, without the envelope the model reads. The caller
/// takes the sender from the delivery, never from the text.
pub(crate) fn message_body(sender: &str, text: &str) -> Option<String> {
    let body = text.strip_prefix(&opening(sender))?.strip_suffix(CLOSING)?;
    Some(unescape(body))
}

use crate::delegation::{children, recipient};

/// Restrict discovery to this conversation's children. A model should
/// never discover sessions belonging to a different chat.
pub fn list(ctx: &ToolContext, args: &Map<String, Value>) -> Result<ToolOutcome, ToolError> {
    if args.contains_key("channel") || args.contains_key("q") {
        return Err("Channel search is unavailable.".into());
    }
    let cursor = string_cursor(args)?;
    let mut page = children(ctx)?
        .into_iter()
        .filter(|a| !a.status.terminal())
        .skip(cursor)
        .take(51)
        .map(|a| {
            format!(
                "{} [{}] ({})",
                a.config.spec().name,
                a.id,
                a.status.as_str()
            )
        })
        .collect::<Vec<_>>();
    if ctx.agent.is_some() && cursor == 0 {
        page.insert(0, "main (parent)".into());
    }
    if page.len() > 50 {
        page[50] = format!("Next cursor: {}", cursor + 50);
    }
    let text = if page.is_empty() {
        "No reachable agents".to_owned()
    } else {
        page.join("\n")
    };
    Ok(ToolOutcome::ok(format!(
        "This session is {}.\n\n{text}",
        ctx.conversation
    )))
}

pub fn stop(
    ctx: &ToolContext,
    args: &Map<String, Value>,
    shell: &dyn syzygy_local_tools::shell::BackgroundJobs,
) -> Result<ToolOutcome, ToolError> {
    let name = super::string(args, "task_id")
        .or_else(|| super::string(args, "shell_id"))
        .ok_or("missing task_id")?;
    let owner = syzygy_local_tools::shell::Owner {
        engine: ctx.engine.clone(),
        conversation: ctx.conversation.clone(),
    };
    if shell.stop_background(&owner, name) {
        return Ok(ToolOutcome::ok(format!("Task {name} stopped.")));
    }
    let id = match recipient(ctx, name, false) {
        Ok(id) => id,
        Err(crate::delegation::RecipientError::Missing) => {
            return Ok(super::deferred::failure(format!(
                "No task found with ID: {name}"
            )));
        }
        Err(e) => return Err(e.into()),
    };
    if ctx
        .engine
        .cancel_tree(&id)
        .map_err(|e| e.to_string())?
        .is_empty()
    {
        return Err("The task has already ended.".into());
    }
    Ok(ToolOutcome::ok(format!("Task {id} stopped.")))
}

pub fn send(
    ctx: &ToolContext,
    args: &Map<String, Value>,
    tasks: &std::path::Path,
) -> Result<ToolOutcome, ToolError> {
    let name = super::string(args, "to").ok_or("missing recipient")?;
    let text = super::string(args, "message")
        .filter(|s| !s.trim().is_empty())
        .ok_or("missing message")?;
    if name == "main" && ctx.agent.is_some() {
        return crate::delegation::parent(
            ctx,
            Value::Null,
            |id| format!("{}{}{CLOSING}", opening(id), escape(text)),
            r#"{"success":true,"message":"Message delivered to main"}"#,
        );
    }
    let id = match recipient(ctx, name, true) {
        Ok(id) => id,
        Err(crate::delegation::RecipientError::Missing) => {
            let message = Value::String(format!(
                "No agent named '{name}' is reachable.\nUse ListAgents to see everyone you can message."
            ));
            return Ok(ToolOutcome::ok(format!(
                r#"{{"success":false,"message":{message}}}"#
            )));
        }
        Err(e) => return Err(e.into()),
    };
    let mut outcome = DelegateTool::steer(ctx, &id, text)?;
    if let Some(pending) = &mut outcome.pending {
        pending.detail["report_format"] = "claude-code".into();
        pending.detail["description"] = args.get("summary").cloned().unwrap_or(Value::Null);
    }
    receipt(&mut outcome, tasks)?;
    if outcome.ok {
        let short = id.strip_prefix("agent-").unwrap_or(&id);
        let display = short.chars().take(7).collect::<String>();
        let reference = short.chars().take(6).collect::<String>();
        let id = Value::String(id);
        outcome.text = if outcome.pending.is_some() {
            format!(
                r#"{{"success":true,"message":"Resuming agent {display}","resumedAgentId":{id},"pin":{{"id":{id},"name":{id},"ref":"{reference}"}}}}"#
            )
        } else {
            format!(r#"{{"success":true,"message":"Message delivered to {display}"}}"#)
        };
    }
    Ok(outcome)
}

fn string_cursor(args: &Map<String, Value>) -> Result<usize, ToolError> {
    args.get("cursor")
        .and_then(Value::as_str)
        .unwrap_or("0")
        .parse()
        .map_err(|_| "Invalid agent cursor".into())
}

/// Render only reports recorded by the engine for this profile's Agent tool.
pub(crate) fn report(content: &MessageContent) -> Option<String> {
    let fields = content.result()?;
    let get = |key: &str| fields.get(key).and_then(Value::as_str);
    let id = get("subAgentId")?;
    let call = get("call_id")?;
    let status = get("status")?;
    let role = get("role")?;
    let result = fields.get("result");
    let workspace = get("workspace")
        .map(|dir| format!("\nWorktree: {dir}"))
        .unwrap_or_default();
    let usage = || {
        let counts = result?.get("usage")?;
        Some((
            counts.get("total_tokens")?.as_u64()?,
            counts.get("tool_uses")?.as_u64()?,
            fields.get("duration_ms")?.as_u64()?,
        ))
    };
    let text = result
        .and_then(|v| {
            v.get("summary")
                .or_else(|| v.get("error"))
                .unwrap_or(v)
                .as_str()
        })
        .unwrap_or(content.text());
    if content.correlation().is_some() {
        let report = text.replace("\r\n", "\n").replace(['\r', '\n'], "\n  ");
        let stats=usage().map(|(tokens,tools,ms)|format!("\n<usage>subagent_tokens: {tokens}\ntool_uses: {tools}\nduration_ms: {ms}</usage>")).unwrap_or_default();
        return Some(format!(
            "{}\n  {report}\nagentId: {id} (use SendMessage with to: '{id}', summary: '<5-10 word recap>' to continue this agent){workspace}{stats}",
            include_str!("handback.md")
        ));
    }
    let output = get(OUTPUT_FILE)
        .map(|s| format!("\n<output-file>{}</output-file>", escape(s)))
        .unwrap_or_default();
    let label = get("description").unwrap_or(role);
    let summary = if status == "completed" {
        format!("Agent \"{label}\" finished")
    } else {
        format!("Agent \"{label}\" {status}")
    };
    let stats=usage().map(|(tokens,tools,ms)|format!("\n<usage><subagent_tokens>{tokens}</subagent_tokens><tool_uses>{tools}</tool_uses><duration_ms>{ms}</duration_ms></usage>")).unwrap_or_default();
    Some(format!(
        "{}\n\n<task-notification>\n<task-id>{}</task-id>\n<tool-use-id>{}</tool-use-id>{output}\n<status>{}</status>\n<summary>{}</summary>\n<note>A task-notification fires each time this agent stops with no live background children of its own. The user can send it another message and resume it, so the same task-id may notify more than once.</note>\n<result>{}</result>{stats}\n</task-notification>\n</system-reminder>",
        include_str!("notice.md"),
        escape(id),
        escape(call),
        escape(status),
        escape(&summary),
        escape(&format!("{text}{workspace}"))
    ))
}
