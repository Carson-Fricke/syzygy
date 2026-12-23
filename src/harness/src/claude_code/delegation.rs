//! The profile translates calls and reports. The engine owns admission,
//! child creation, correlation, settlement, cancellation and replay.
use runtime::{
    contracts::session::MessageContent,
    engine::{
        Agent, Certainty, DelegateTool, Delegation, Participant, ToolContext, ToolError,
        ToolFailure, ToolOutcome, sources,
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

pub fn builtins() -> &'static std::collections::BTreeMap<String, String> {
    static ROLES: std::sync::OnceLock<std::collections::BTreeMap<String, String>> =
        std::sync::OnceLock::new();
    ROLES.get_or_init(|| {
        serde_json::from_str(include_str!("builtin.json")).expect("pinned agent descriptions")
    })
}

pub(crate) fn launch(
    context: &ToolContext,
    args: &Map<String, Value>,
    workspace: &crate::Workspace,
    approve: &dyn crate::Approve,
    tasks: &std::path::Path,
) -> Result<ToolOutcome, ToolError> {
    let string = |key: &str| args.get(key).and_then(Value::as_str);
    let checkout = || super::worktree::create(workspace, approve);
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
    if !wait {
        receipt(&mut outcome, tasks)?;
    }
    Ok(outcome)
}

fn receipt(outcome: &mut ToolOutcome, tasks: &std::path::Path) -> Result<(), ToolError> {
    let Some(pending) = &mut outcome.pending else {
        return Ok(());
    };
    let id = pending.handle.split('#').next().unwrap_or_default();
    let allocate = || -> std::io::Result<_> {
        std::fs::create_dir_all(tasks)?;
        let (_, path) = tempfile::Builder::new()
            .prefix("agent-")
            .suffix(".output")
            .tempfile_in(tasks)?
            .keep()?;
        Ok(crate::workspace::plain(&path).display().to_string())
    };
    let output = allocate().map_err(|e| format!("Cannot prepare agent transcript: {e}"))?;
    pending.detail["output_file"] = output.clone().into();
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

fn children(ctx: &ToolContext) -> Result<Vec<Agent>, ToolError> {
    let tree = ctx
        .engine
        .agents(&ctx.conversation)
        .map_err(|e| e.to_string())?;
    Ok(tree
        .into_iter()
        .filter(|entry| entry.parent.as_deref() == Some(ctx.conversation.as_str()))
        .filter_map(|entry| match entry.participant {
            Participant::Agent(a) if a.task && a.status.as_str() != "cancelled" => Some(*a),
            _ => None,
        })
        .collect())
}

fn recipient(ctx: &ToolContext, name: &str, resume: bool) -> Result<String, ToolError> {
    let mut agents = children(ctx)?;
    agents.retain(|a| resume || !a.status.terminal());
    if let Some(agent) = agents.iter().find(|a| a.id == name) {
        return Ok(agent.id.clone());
    }
    let mut matches = agents.into_iter().filter(|a| a.config.spec().name == name);
    let Some(agent) = matches.next() else {
        return Err("No active child with that name or ID.".into());
    };
    if matches.next().is_some() {
        return Err("Several active agents have that name. Use the agent ID.".into());
    }
    Ok(agent.id)
}

pub fn stop(
    ctx: &ToolContext,
    args: &Map<String, Value>,
    shell: &dyn crate::Shell,
) -> Result<ToolOutcome, ToolError> {
    let name = super::string(args, "task_id")
        .or_else(|| super::string(args, "shell_id"))
        .ok_or("missing task_id")?;
    let owner = crate::shell::Owner {
        engine: ctx.engine.clone(),
        conversation: ctx.conversation.clone(),
    };
    if shell.stop_background(&owner, name) {
        return Ok(ToolOutcome::ok(format!("Task {name} stopped.")));
    }
    let id = match recipient(ctx, name, false) {
        Ok(id) => id,
        Err(e) if e.message.starts_with("No active child") => {
            return Ok(super::deferred::failure(format!(
                "No task found with ID: {name}"
            )));
        }
        Err(e) => return Err(e),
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
        let caller = ctx
            .engine
            .conversation(&ctx.conversation)
            .map_err(|e| e.to_string())?;
        if let Some(parent) = caller.parent.as_ref()
            && Agent::assignment(&caller)
                .is_some_and(|a| a.task && a.returns_to.as_ref() == Some(parent))
        {
            use runtime::{
                contracts::MessageDirection,
                engine::{Append, Delivery},
            };
            let message = runtime::contracts::session::SessionMessage::new(
                format!("child-message-{}", ctx.idempotency_key),
                MessageDirection::Incoming,
                std::sync::Arc::new(
                    MessageContent::new(
                        format!(
                            "<teammate-message teammate_id=\"{}\">\n{}\n</teammate-message>",
                            escape(&caller.id),
                            escape(text)
                        ),
                        sources::AGENT,
                        None,
                        None,
                        Vec::new(),
                    )
                    .map_err(|e| e.to_string())?,
                ),
                0,
            )
            .map_err(|e| e.to_string())?;
            let append = Append::delivery(
                parent,
                &Delivery::new(message, sources::AGENT).actor(&caller.id),
            )
            .map_err(|e| e.to_string())?;
            return Ok(ToolOutcome::ok(
                r#"{"success":true,"message":"Message delivered to main"}"#,
            )
            .with_append(append));
        }
    }
    let id = match recipient(ctx, name, true) {
        Ok(id) => id,
        Err(e) if e.message.starts_with("No active child") => {
            let message = Value::String(format!(
                "No agent named '{name}' is reachable.\nUse ListAgents to see everyone you can message."
            ));
            return Ok(ToolOutcome::ok(format!(
                r#"{{"success":false,"message":{message}}}"#
            )));
        }
        Err(e) => return Err(e),
    };
    let mut outcome = DelegateTool::steer(ctx, &id, text)?;
    if let Some(pending) = &mut outcome.pending {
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
pub fn report(content: &MessageContent) -> Option<String> {
    if content.source() != sources::CHILD {
        return None;
    }
    let fields = content.result()?;
    if !matches!(fields.get("tool")?.as_str()?, "Agent" | "SendMessage") {
        return None;
    }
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
    let output = get("output_file")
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
