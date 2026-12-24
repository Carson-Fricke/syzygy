//! Codex names tasks by path. Bind those paths to the engine's durable
//! handles rather than maintaining a second agent registry.
use crate::delegation;
use runtime::{
    contracts::session::MessageContent,
    engine::{
        Action, Control, DelegateTool, Delegation, ToolContext, ToolError, ToolOutcome, Window,
        kinds, read::Fact, sources,
    },
};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    sync::LazyLock,
    time::{Duration, Instant},
};

pub static DIRECT: LazyLock<BTreeMap<String, Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("vendor/direct.json")).expect("pinned Codex tools")
});
type Args = Map<String, Value>;
type Result<T> = std::result::Result<T, ToolError>;

fn names(ctx: &ToolContext) -> Result<BTreeMap<String, String>> {
    names_of(ctx, &ctx.conversation)
}
fn names_of(ctx: &ToolContext, conversation: &str) -> Result<BTreeMap<String, String>> {
    let mut names = BTreeMap::new();
    for event in ctx
        .engine
        .events(
            conversation,
            Window {
                kinds: &[kinds::PENDING],
                ..Default::default()
            },
        )
        .map_err(|e| e.to_string())?
    {
        if let Fact::Awaiting(wait) = event.fact
            && wait.kind == "agent"
            && let Some(name) = wait.detail.get("task_name").and_then(Value::as_str)
        {
            names.insert(
                name.to_owned(),
                wait.handle.split('#').next().unwrap_or_default().to_owned(),
            );
        }
    }
    Ok(names)
}

fn field<'a>(args: &'a Args, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("missing {key}").into())
}

fn check_slot(ctx: &ToolContext) -> Result<()> {
    let active = delegation::children(ctx)?
        .iter()
        .filter(|a| !a.status.terminal())
        .count();
    if active >= 3 {
        return Err("no free agent slots".into());
    }
    Ok(())
}

pub fn invoke(ctx: &ToolContext, args: &Args) -> Result<ToolOutcome> {
    let name = ctx.tool.as_str();
    match name {
        "request_user_input_async" | "send_message_to_user_async" => {
            let message = if name == "request_user_input_async" {
                args.get("questions")
                    .and_then(Value::as_array)
                    .ok_or("expected questions")?
                    .iter()
                    .map(|q| {
                        let mut title = q["title"].as_str().unwrap_or_default().trim().to_owned();
                        if let Some(options) = q["options"].as_array() {
                            for option in options.iter().filter_map(Value::as_str) {
                                title.push_str(&format!("\n- {option}"));
                            }
                        }
                        title
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n")
            } else {
                field(args, "message")?.to_owned()
            };
            if message.is_empty() {
                return Err("missing user message".into());
            }
            ctx.notify(format!("\n{message}\n"))?;
            let mut result = args.clone();
            result.insert("operator_message".into(), message.into());
            Ok(
                ToolOutcome::ok("Message sent. The user can reply while work continues.")
                    .with_result(result),
            )
        }
        "sleep" | "wait_agent" => wait(ctx, args, name == "sleep"),
        "list_agent_models" => {
            let models = DelegateTool::models(ctx)?
                .into_iter()
                .map(|m| {
                    json!({
                        "model":m.model,
                        "reasoning_efforts":m.reasoning,
                        "default_reasoning_effort":m.default_reasoning
                    })
                })
                .collect::<Vec<_>>();
            Ok(ToolOutcome::ok(json!(models).to_string()))
        }
        "spawn_agent" => {
            let task = field(args, "task_name")?;
            if task.len() > 64
                || !task
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            {
                return Err("invalid task name".into());
            }
            if names(ctx)?.contains_key(task) {
                return Err("task name already exists, use followup_task".into());
            }
            check_slot(ctx)?;
            let inherit = match args
                .get("fork_turns")
                .and_then(Value::as_str)
                .unwrap_or("all")
            {
                "all" => true,
                "none" => false,
                _ => return Err("fork_turns must be all or none".into()),
            };
            let choice = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_owned);
            if inherit && (choice("model").is_some() || choice("reasoning_effort").is_some()) {
                return Err("full-history forks inherit the model and effort".into());
            }
            let roles = ctx
                .configuration()
                .map_err(|e| e.to_string())?
                .last_request
                .ok_or("missing offer")?
                .delegates;
            let role = roles.into_iter().find(|r| r == task);
            let mut outcome = DelegateTool::launch(
                ctx,
                role,
                field(args, "message")?,
                Delegation {
                    inherit_history: inherit,
                    model: choice("model"),
                    reasoning: choice("reasoning_effort"),
                    description: Some(task.into()),
                    ..Default::default()
                },
            )?;
            if let Some(p) = &mut outcome.pending {
                p.detail["task_name"] = task.into();
                outcome.text = json!({"task_name":format!("/root/{task}")}).to_string();
            }
            Ok(outcome)
        }
        "list_agents" => {
            let names = names(ctx)?;
            let mut agents = vec![json!({"agent_name":"/root","agent_status":"running"})];
            for (name, id) in names {
                let agent = ctx.engine.agent(&id).map_err(|e| e.to_string())?;
                agents.push(json!({"agent_name":format!("/root/{name}"),"agent_status":agent.status.as_str()}));
            }
            Ok(ToolOutcome::ok(json!({"agents":agents}).to_string()))
        }
        "send_message" | "followup_task" | "interrupt_agent" => {
            let target = field(args, "target")?;
            if ctx.agent.is_some() && target == "/root" && name == "send_message" {
                let body = field(args, "message")?;
                let parent = ctx
                    .engine
                    .conversation(&ctx.conversation)
                    .map_err(|e| e.to_string())?
                    .parent
                    .ok_or("missing parent")?;
                let sender = names_of(ctx, &parent)?
                    .into_iter()
                    .find(|(_, id)| *id == ctx.conversation)
                    .ok_or("missing task name")?
                    .0;
                return delegation::parent(
                    ctx,
                    |_| {
                        format!(
                            "Message Type: MESSAGE\nTask name: /root\nSender: /root/{sender}\nPayload:\n{body}"
                        )
                    },
                    "Message delivered.",
                );
            }
            let target = target.strip_prefix("/root/").unwrap_or(target);
            let names = names(ctx)?;
            let (task, id) = names
                .iter()
                .find(|(n, i)| *n == target || *i == target)
                .ok_or("unknown child task")?;
            let id = delegation::recipient(ctx, id, name == "followup_task")?;
            if name == "interrupt_agent" {
                let previous = ctx.engine.agent(&id).map_err(|e| e.to_string())?.status;
                // Stop this turn and settle the parent's wait. A cancellation would
                // permanently forbid reopening the same task on followup_task.
                ctx.engine
                    .control(&id, Control::new(Action::Stop))
                    .map_err(|e| e.to_string())?;
                ctx.engine
                    .end_agent(&id, false, json!({"error":"Interrupted by parent."}))
                    .map_err(|e| e.to_string())?;
                return Ok(ToolOutcome::ok(
                    json!({"previous_status":previous.as_str()}).to_string(),
                ));
            }
            if name == "followup_task"
                && ctx
                    .engine
                    .agent(&id)
                    .map_err(|e| e.to_string())?
                    .status
                    .terminal()
            {
                check_slot(ctx)?;
            }
            let mut outcome = DelegateTool::steer(ctx, &id, field(args, "message")?)?;
            if outcome.ok {
                outcome.text.clear();
            }
            if let Some(p) = &mut outcome.pending {
                p.detail["description"] = task.clone().into();
                p.detail["task_name"] = task.clone().into();
            }
            Ok(outcome)
        }
        _ => Err("unknown Codex tool".into()),
    }
}

// Bound waits and wake on a new delivery, stop or cancellation. Only read
// journal entries newer than the request rather than polling the full log.
fn wait(ctx: &ToolContext, args: &Args, sleep: bool) -> Result<ToolOutcome> {
    let ms = if sleep {
        args.get("duration_ms")
            .and_then(Value::as_u64)
            .filter(|n| (1..=43_200_000).contains(n))
            .ok_or("invalid sleep duration")?
    } else {
        args.get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(30_000)
            .clamp(10_000, 3_600_000)
    };
    let start = Instant::now();
    let limit = Duration::from_millis(ms);
    let mut after = ctx
        .engine
        .events(
            &ctx.conversation,
            Window {
                newest_first: true,
                limit: Some(1),
                kinds: &[kinds::MODEL],
                ..Default::default()
            },
        )
        .map_err(|e| e.to_string())?
        .first()
        .map(|event| event.position);
    let mut reason = "timeout";
    'watch: loop {
        for event in ctx
            .engine
            .events(
                &ctx.conversation,
                Window {
                    after,
                    ..Default::default()
                },
            )
            .map_err(|e| e.to_string())?
        {
            after = Some(event.position);
            match event.fact {
                Fact::Returned(_) => reason = "agent update",
                Fact::Input(_) | Fact::Control(_) => reason = "interrupted",
                _ => continue,
            }
            break 'watch;
        }
        if !sleep
            && delegation::children(ctx)?
                .iter()
                .all(|a| a.status.terminal())
        {
            reason = "no active agents";
            break;
        }
        let left = limit.saturating_sub(start.elapsed());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(Duration::from_millis(200)));
    }
    let summary = if sleep {
        json!({"reason":reason,"elapsed_ms":start.elapsed().as_millis()})
    } else {
        let message = match reason {
            "timeout" => "Wait timed out.",
            "interrupted" => "Wait interrupted by new input.",
            _ => "Wait completed.",
        };
        json!({"message":message,"timed_out":reason=="timeout"})
    };
    Ok(ToolOutcome::ok(summary.to_string()))
}

pub fn report(content: &MessageContent) -> Option<String> {
    let fields = content.result()?;
    if content.source() != sources::CHILD
        || !matches!(
            fields.get("tool")?.as_str()?,
            "spawn_agent" | "followup_task"
        )
    {
        return None;
    }
    let name = fields.get("description")?.as_str()?;
    let payload = fields
        .get("result")
        .map(|v| v.get("summary").or_else(|| v.get("error")).unwrap_or(v));
    let text = payload
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string())
        })
        .unwrap_or_else(|| content.text().to_owned());
    Some(format!(
        "Message Type: FINAL_ANSWER\nTask name: /root\nSender: /root/{name}\nPayload:\n{text}"
    ))
}
