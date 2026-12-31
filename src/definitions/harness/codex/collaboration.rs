//! Codex names tasks by path. Bind those paths to the engine's durable
//! handles rather than maintaining a second agent registry.
use crate::delegation;
use runtime::contracts::model::AgentRoute;
use runtime::{
    contracts::session::MessageContent,
    engine::{
        Action, Control, DelegateTool, Delegation, ToolContext, ToolError, ToolOutcome, Window,
        kinds, read::Fact,
    },
};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    sync::LazyLock,
    time::{Duration, Instant},
};

pub(crate) static ASSIGNMENTS: LazyLock<Vec<runtime::contracts::model::AssignmentTool>> =
    LazyLock::new(|| {
        ["spawn_agent", "send_message", "followup_task"]
            .into_iter()
            .map(|name| runtime::contracts::model::AssignmentTool {
                namespace: Some("collaboration".into()),
                name: name.into(),
            })
            .collect()
    });

pub static DIRECT: LazyLock<BTreeMap<String, Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("vendor/direct.json")).expect("pinned Codex tools")
});
const OPERATOR_MESSAGE: &str = "operator_message";
pub fn operator_message(result: &runtime::engine::read::CallResult) -> Option<&str> {
    result.message.result(OPERATOR_MESSAGE)?.as_str()
}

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
            && let Some(child) = wait.initial_agent()
            && let Some(name) = wait.agent_name()
        {
            names.insert(name.to_owned(), child.to_owned());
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

/// Recover names from committed pending entries. Reopening a task keeps its path.
fn path(ctx: &ToolContext, id: &str) -> Result<String> {
    let mut segments = vec![];
    let mut child = id.to_owned();
    while child != ctx.chat {
        let Some(parent) = ctx
            .engine
            .conversation(&child)
            .map_err(|e| e.to_string())?
            .parent
        else {
            break;
        };
        let Some((name, _)) = names_of(ctx, &parent)?
            .into_iter()
            .find(|(_, id)| id == &child)
        else {
            break;
        };
        segments.push(name);
        child = parent;
    }
    let mut path = "/root".to_owned();
    for segment in segments.into_iter().rev() {
        path.push('/');
        path.push_str(&segment);
    }
    Ok(path)
}

fn envelope(kind: &str, author: &str, recipient: &str, text: &str) -> String {
    format!("Message Type: {kind}\nTask name: {recipient}\nSender: {author}\nPayload:\n{text}")
}

// Preserve the provider's opaque tool argument byte-for-byte. Only the
// header is readable input. Final reports use ordinary text throughout.
fn assignment(
    ctx: &ToolContext,
    kind: &str,
    author: &str,
    recipient: &str,
    body: &str,
) -> Result<(String, Value)> {
    use runtime::contracts::model::Assignment;
    let origin = if ctx.assignment.unwrap_or(Assignment::Encrypted) == Assignment::Encrypted {
        Some(
            ctx.configuration()
                .map_err(|e| e.to_string())?
                .last_request
                .ok_or("missing assignment origin")?,
        )
    } else {
        None
    };
    let route = AgentRoute::task(
        author,
        recipient,
        envelope(kind, author, recipient, ""),
        origin.as_ref().map(|request| {
            (
                &request.resolved.binding,
                request.provider_model.contract.as_ref(),
            )
        }),
    );
    Ok((body.to_owned(), route))
}

pub use syzygy_coding_agent::builtins::MAX_WORKERS;

fn check_slot(ctx: &ToolContext) -> Result<()> {
    use runtime::engine::Participant;
    let tree = ctx.engine.agents(&ctx.chat).map_err(|e| e.to_string())?;
    let active = tree.iter().filter(|entry| {
        matches!(&entry.participant, Participant::Agent(a) if a.task && !a.status.terminal())
    }).count();
    if active >= MAX_WORKERS {
        return Err("no free agent slots".into());
    }
    Ok(())
}

pub(crate) fn named_delegates(agent: &runtime::engine::configuration::AgentConfig) -> bool {
    !agent.delegates().is_empty() && agent.spec().metadata.get("builtin_delegates").is_none()
}

pub(crate) fn assignment_tool(name: &str) -> bool {
    ASSIGNMENTS.iter().any(|tool| tool.name == name)
}

fn saved_role(
    ctx: &ToolContext,
    roles: &[String],
    task: &str,
    model: Option<&str>,
) -> Result<String> {
    if let Some(role) = roles.iter().find(|role| role.as_str() == task) {
        return Ok(role.clone());
    }
    if let [role] = roles {
        return Ok(role.clone());
    }
    if let Some(model) = model {
        let choices = DelegateTool::model_choices(ctx)?;
        let mut matches = choices
            .into_iter()
            .filter(|choice| choice.facts.model == model);
        if let Some(choice) = matches.next()
            && matches.next().is_none()
        {
            return Ok(choice.role);
        }
    }
    Err("Choose a saved role as task_name or a unique model from list_agent_models.".into())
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
            result.insert(OPERATOR_MESSAGE.into(), message.into());
            Ok(
                ToolOutcome::ok("Message sent. The user can reply while work continues.")
                    .with_result(result),
            )
        }
        "sleep" | "wait_agent" => wait(ctx, args, name == "sleep"),
        "list_agent_models" => {
            let named = named_delegates(&ctx.configuration().map_err(|e| e.to_string())?.config);
            let models = DelegateTool::model_choices(ctx)?
                .into_iter()
                .map(|choice| {
                    let m = choice.facts;
                    let mut row = json!({
                        "model":m.model,
                        "reasoning_efforts":m.reasoning,
                        "default_reasoning_effort":m.default_reasoning
                    });
                    if named {
                        row["role"] = choice.role.into();
                        row["provider"] = choice.provider.into();
                        row["default"] = choice.is_default.into();
                    }
                    row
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
            let saved = ctx.configuration().map_err(|e| e.to_string())?;
            let named = named_delegates(&saved.config);
            let inherit = match args
                .get("fork_turns")
                .and_then(Value::as_str)
                .unwrap_or(if named { "none" } else { "all" })
            {
                "all" => true,
                "none" => false,
                _ => return Err("fork_turns must be all or none".into()),
            };
            let choice = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_owned);
            if inherit && (choice("model").is_some() || choice("reasoning_effort").is_some()) {
                return Err("full-history forks inherit the model and effort".into());
            }
            let roles = saved.last_request.ok_or("missing offer")?.delegates;
            let model = choice("model");
            let role = if named {
                Some(saved_role(ctx, &roles, task, model.as_deref())?)
            } else {
                roles.into_iter().find(|r| r == task)
            };
            let parent = path(ctx, &ctx.conversation)?;
            let child = format!("{parent}/{task}");
            let (message, data) =
                assignment(ctx, "NEW_TASK", &parent, &child, field(args, "message")?)?;
            let mut outcome = DelegateTool::launch(
                ctx,
                role,
                &message,
                Delegation {
                    data,
                    inherit_history: inherit,
                    model,
                    reasoning: choice("reasoning_effort"),
                    description: Some(task.into()),
                    ..Default::default()
                },
            )?;
            if let Some(p) = &mut outcome.pending {
                p.detail["task_name"] = task.into();
                p.detail["assignment"] = json!(ctx.assignment);
                p.detail["report_format"] = "codex".into();
                AgentRoute::report(&mut p.detail, &child, &parent);
                outcome.text = json!({"task_name":child}).to_string();
            }
            Ok(outcome)
        }
        "list_agents" => {
            use runtime::engine::Participant;
            let prefix = args
                .get("path_prefix")
                .and_then(Value::as_str)
                .unwrap_or("/root");
            let mut agents = Vec::new();
            let mut add = |name: &str, status: &str| {
                if name == prefix
                    || name
                        .strip_prefix(prefix)
                        .is_some_and(|suffix| suffix.starts_with('/'))
                {
                    agents.push(json!({"agent_name":name,"agent_status":status}));
                }
            };
            add("/root", "running");
            for entry in ctx.engine.agents(&ctx.chat).map_err(|e| e.to_string())? {
                if let Participant::Agent(agent) = entry.participant
                    && agent.task
                {
                    let name = path(ctx, &agent.id)?;
                    if name != "/root" {
                        add(&name, agent.status.as_str());
                    }
                }
            }
            Ok(ToolOutcome::ok(json!({"agents":agents}).to_string()))
        }
        "send_message" | "followup_task" | "interrupt_agent" => {
            let target = field(args, "target")?;
            let caller = path(ctx, &ctx.conversation)?;
            if name == "send_message"
                && let Some((parent, _)) = caller.rsplit_once('/')
                && !parent.is_empty()
                && target == parent
            {
                let (text, data) =
                    assignment(ctx, "MESSAGE", &caller, parent, field(args, "message")?)?;
                return delegation::parent(ctx, data, |_| text, "Message delivered.");
            }
            let target = target.strip_prefix(&format!("{caller}/")).unwrap_or(target);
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
            let child = format!("{caller}/{task}");
            let kind = if name == "followup_task" {
                "NEW_TASK"
            } else {
                "MESSAGE"
            };
            let (text, data) = assignment(ctx, kind, &caller, &child, field(args, "message")?)?;
            let mut outcome = DelegateTool::steer_with(ctx, &id, &text, data)?;
            if outcome.ok {
                outcome.text.clear();
            }
            if let Some(p) = &mut outcome.pending {
                p.detail["description"] = task.clone().into();
                p.detail["report_format"] = "codex".into();
                AgentRoute::report(&mut p.detail, &child, &caller);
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

pub(crate) fn report(content: &MessageContent) -> Option<String> {
    let fields = content.result()?;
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
    let route = AgentRoute::from_fields(fields);
    let fallback = format!("/root/{name}");
    let sender = route.and_then(AgentRoute::author).unwrap_or(&fallback);
    let parent = route.and_then(AgentRoute::recipient).unwrap_or("/root");
    Some(envelope("FINAL_ANSWER", sender, parent, &text))
}
