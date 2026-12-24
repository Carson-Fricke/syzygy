//! Deferred code-mode helpers. Goals are attributes of the host chat, so
//! reopening the workspace needs no additional database or scheduler.
use chrono::Utc;
use runtime::{
    contracts::model::{PlanStep, PlanUpdate, StepStatus, ToolEffect},
    engine::{ToolContext, ToolError, ToolOutcome, Window, kinds, read::Fact},
};
use serde_json::{Map, Value, json};

type Args = Map<String, Value>;

fn goal(ctx: &ToolContext, args: &Args) -> Result<ToolOutcome, ToolError> {
    if ctx.conversation != ctx.chat {
        return Err("only the primary chat can change goals".into());
    }
    let mut goal = ctx
        .engine
        .chat(&ctx.chat)
        .map_err(|e| e.to_string())?
        .attributes
        .remove("codex_goal")
        .unwrap_or(Value::Null);
    let save = ctx.tool != "goals__get_goal";
    let now = Utc::now().timestamp();
    if ctx.tool == "goals__create_goal" {
        if !goal.is_null()
            && goal["status"] != "complete"
            && goal["created_by"] != ctx.idempotency_key
        {
            return Err("a goal is already unfinished".into());
        }
        if goal["created_by"] != ctx.idempotency_key {
            let objective = args
                .get("objective")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("empty objective")?;
            let start = ctx
                .engine
                .events(
                    &ctx.chat,
                    Window {
                        newest_first: true,
                        limit: Some(1),
                        ..Default::default()
                    },
                )
                .map_err(|e| e.to_string())?
                .first()
                .map(|e| e.position);
            goal = json!({"objective":objective,"status":"active","created_at":now,"created_by":ctx.idempotency_key,"start":start});
            if let Some(value) = args.get("token_budget") {
                let budget = value
                    .as_u64()
                    .filter(|n| *n > 0)
                    .ok_or("expected a positive token budget")?;
                goal["token_budget"] = budget.into();
            }
        }
    }
    if goal.is_null() && save {
        return Err("no active goal".into());
    }
    if goal["status"] == "active" {
        let events = ctx
            .engine
            .events(
                &ctx.chat,
                Window {
                    after: goal["start"].as_u64(),
                    kinds: &[kinds::MODEL_END],
                    ..Default::default()
                },
            )
            .map_err(|e| e.to_string())?;
        let used = events
            .iter()
            .filter_map(|event| match &event.fact {
                Fact::RequestEnded(end) => end.usage?.normalized()?.total_tokens,
                _ => None,
            })
            .fold(0_u64, u64::saturating_add);
        goal["tokens_used"] = used.into();
        goal["elapsed_seconds"] = (now - goal["created_at"].as_i64().unwrap_or(now))
            .max(0)
            .into();
        if let Some(budget) = goal["token_budget"].as_u64() {
            goal["remaining_tokens"] = budget.saturating_sub(used).into();
            if used >= budget {
                goal["status"] = "budget_limited".into();
            }
        }
    }
    if ctx.tool == "goals__update_goal" && goal["status"] != "budget_limited" {
        if goal["status"] != "active" {
            return Err("the goal is not active".into());
        }
        let status = args
            .get("status")
            .and_then(Value::as_str)
            .filter(|s| matches!(*s, "paused" | "blocked" | "complete"))
            .ok_or("invalid status")?;
        goal["status"] = status.into();
    }
    if save || goal["status"] == "budget_limited" {
        ctx.engine
            .update_chat(
                &ctx.chat,
                Map::from_iter([("codex_goal".into(), goal.clone())]),
            )
            .map_err(|e| e.to_string())?;
    }
    if let Some(data) = goal.as_object_mut() {
        data.remove("created_by");
        data.remove("start");
    }
    Ok(ToolOutcome::ok("").with_result(Map::from_iter([("goal".into(), goal)])))
}

pub fn call(ctx: &ToolContext, args: &Args) -> Result<ToolOutcome, ToolError> {
    match ctx.tool.as_str() {
        "clock__curr_time" => Ok(ToolOutcome::ok("").with_result(Map::from_iter([(
            "current_time".into(),
            Utc::now()
                .format("%Y-%m-%d %H:%M:%S UTC")
                .to_string()
                .into(),
        )]))),
        "update_plan" => {
            let mut steps = Vec::new();
            let mut active = false;
            for item in args
                .get("plan")
                .and_then(Value::as_array)
                .ok_or("missing plan")?
            {
                let text = item["step"]
                    .as_str()
                    .filter(|t| !t.trim().is_empty())
                    .ok_or("empty plan step")?
                    .to_owned();
                let status = match item["status"].as_str() {
                    Some("pending") => StepStatus::Pending,
                    Some("in_progress") if !active => {
                        active = true;
                        StepStatus::InProgress
                    }
                    Some("completed") => StepStatus::Completed,
                    _ => return Err("invalid step status or more than one active step".into()),
                };
                steps.push(PlanStep { text, status });
            }
            Ok(
                ToolOutcome::ok("Plan updated").with_effect(ToolEffect::Plan(PlanUpdate {
                    steps,
                    explanation: args
                        .get("explanation")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                })),
            )
        }
        _ => goal(ctx, args),
    }
}

pub(super) fn spec(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "parameters": {
            "type":"object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        }
    })
}

pub fn specs() -> Vec<Value> {
    vec![
        spec(
            "clock__curr_time",
            "Return the current time in UTC.",
            json!({}),
            &[],
        ),
        spec(
            "goals__get_goal",
            "Get the current goal, status, elapsed time and token usage for this chat.",
            json!({}),
            &[],
        ),
        spec(
            "goals__create_goal",
            "Create a goal only when explicitly requested. Set a token budget only when requested. An unfinished goal cannot be replaced.",
            json!({"objective":{"type":"string"},"token_budget":{"type":"integer","minimum":1}}),
            &["objective"],
        ),
        spec(
            "goals__update_goal",
            "Mark complete only after verification, paused only by explicit request, or blocked after three consecutive attempts without progress.",
            json!({"status":{"type":"string","enum":["complete","blocked","paused"]}}),
            &["status"],
        ),
        spec(
            "update_plan",
            "Update the plan. At most one step can be in progress.",
            json!({"explanation":{"type":"string"},"plan":{"type":"array","items":{"type":"object","properties":{"step":{"type":"string"},"status":{"type":"string","enum":["pending","in_progress","completed"]}},"required":["step","status"],"additionalProperties":false}}}),
            &["plan"],
        ),
    ]
}
