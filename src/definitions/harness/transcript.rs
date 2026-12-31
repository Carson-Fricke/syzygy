//! Model-facing task reports and the compatible JSONL transcript export.
use runtime::{
    contracts::session::{MessageContent, SessionMessage},
    engine::{
        read::{Event, Fact, Recovery, failures},
        sources,
    },
};
use serde_json::Value;
/// How the agent reads an incoming message: operator input and runtime
/// notices as their text, and a tool result as what the tool reported.
pub fn render(message: &SessionMessage) -> String {
    let content = message.content();
    if let Some(recovery) = Recovery::read(message) {
        let guidance = match recovery {
            Recovery::Retry(Some(failures::TRUNCATED))
            | Recovery::Continuation(failures::TRUNCATED) => {
                "Continue with a smaller step and a shorter response."
            }
            Recovery::Retry(_) => {
                "Continue the existing task from retained messages and tool results. Reconcile retained job IDs before resubmitting work. If the response was unusable, take a smaller actionable step."
            }
            Recovery::Continuation(failures::COMPLETION_REQUIRED) => {
                "Use the advertised completion tool through a native tool call. Tool-call markup in answer text does not execute. Submit the current completion contract without repeating completed work."
            }
            Recovery::Continuation(failures::SCHEMA_LOOP) => {
                "Check the tool schema and repair rejected arguments from their exact violations before retrying."
            }
            Recovery::Continuation(_) => {
                "Resume from retained results and pending job IDs. Reconcile uncertain mutations before any new submission. If an approach repeatedly fails, change it, use smaller executable steps, or return a scoped technical blocker to your supervisor."
            }
            Recovery::Interrupted => {
                "Inspect retained job IDs and results before intentionally starting new work."
            }
            Recovery::ChildRecovering => {
                "Inspect retained outcomes and redirect if useful. Do not duplicate pending submissions."
            }
            Recovery::ChildBlocked => {
                "Check retained results and pending job IDs before redirecting or cancelling the child. Do not duplicate its submissions."
            }
        };
        return format!("{} {guidance}", content.text());
    }
    // New results identify the renderer. Legacy results used the calling tool.
    let report = content.result().and_then(|fields| {
        if content.source() != sources::CHILD {
            return None;
        }
        let format = fields
            .get("report_format")
            .and_then(Value::as_str)
            .or_else(|| {
                if runtime::contracts::model::AgentRoute::from_fields(fields).is_some() {
                    return Some("codex");
                }
                match fields.get("tool")?.as_str()? {
                    "Agent" | "SendMessage" => Some("claude-code"),
                    "spawn_agent" | "followup_task" => Some("codex"),
                    _ => None,
                }
            })?;
        match format {
            "codex" => crate::codex::report(content),
            "claude-code" => crate::claude_code::delegation::report(content),
            _ => None,
        }
    });
    if let Some(report) = report {
        return report;
    }
    if content.correlation().is_some() {
        tool_output(content)
    } else {
        content.text().to_owned()
    }
}

/// What a tool reported, as the harness's own tools send it: its whole
/// output, or its failure's message, with a warning when the failure may
/// have left effects behind.
pub fn tool_output(content: &MessageContent) -> String {
    let field = |key: &str| content.result().and_then(|result| result.get(key));
    if field("ok") == Some(&Value::Bool(true)) {
        let text = field("text").and_then(Value::as_str);
        return text.unwrap_or(content.text()).to_owned();
    }
    let failure = field("failure");
    let detail = |key: &str| failure.and_then(|failure| failure.get(key));
    let message = detail("message").and_then(Value::as_str);
    let mut error = message.unwrap_or(content.text()).to_owned();
    if content.source() == sources::TOOL && content.correlation().is_some() {
        if detail("invalid_object") == Some(&Value::Bool(true)) {
            error.push_str(". Send one raw JSON object.");
        }
        match detail("kind").and_then(Value::as_str) {
            Some(failures::DELEGATE_MODEL) => {
                error.push_str(" Model overrides stay on the delegate's provider and account.");
                if detail("tool").and_then(Value::as_str) == Some("spawn_agent") {
                    error.push_str(" Check list_agent_models and use spawn_agent with the saved role as task_name and fork_turns set to none. If the role is missing, ask the user to reselect the updated agent in this chat.");
                }
            }
            Some(failures::PENDING_RETURNS) => error.push_str(" End your response to wait. Request operator input after the results arrive if a human decision is still required."),
            Some(failures::DESTINATION_MISMATCH) => error.push_str(" A different destination requires a fresh plaintext task."),
            _ => {}
        }
    }
    if detail("certainty").is_some_and(|certainty| certainty == "unknown_outcome") {
        error.push_str(UNKNOWN_OUTCOME);
    }
    error
}

/// The warning after a failure whose effects are unknown.
pub const UNKNOWN_OUTCOME: &str =
    "\n(The call may have taken effect before it failed: check before trying it again.)";

// Export only visible conversation content. Provider replay, account settings,
// configuration events and private reasoning stay in the durable store.
pub fn record_message(
    out: &mut impl std::io::Write,
    event: &Event,
    child: bool,
) -> std::io::Result<()> {
    use serde_json::json;
    let (role, content) = match &event.fact {
        Fact::Input(input) => (
            "user",
            if input.encrypted_assignment().is_some() {
                json!(crate::presentation::prompt(input))
            } else {
                json!(render(&input.message))
            },
        ),
        Fact::Reply(reply) => {
            let mut blocks = Vec::new();
            if !reply.text().is_empty() {
                blocks.push(json!({"type":"text","text":reply.text()}));
            }
            for call in &reply.calls {
                let arguments = crate::presentation::arguments(call);
                let input =
                    serde_json::from_str::<Value>(&arguments).unwrap_or_else(|_| json!(arguments));
                blocks.push(json!({"type":"tool_use","id":call.id,"name":call.name,"input":input}));
            }
            ("assistant", Value::Array(blocks))
        }
        Fact::CallResult(r) => (
            "user",
            json!([{"type":"tool_result","tool_use_id":r.call_id,"is_error":!r.ok,"content":render(&r.message.message)}]),
        ),
        _ => return Ok(()),
    };
    writeln!(
        out,
        "{}",
        json!({"type":role,"agentId":event.conversation,"isSidechain":child,"message":{"role":role,"content":content}})
    )
}

// Older task deliveries carried only the model-facing envelope. Read the
// summary only after the engine has identified a trusted task notification.
pub fn task_summary(text: &str) -> Option<&str> {
    let (_, task) = text.split_once("<task-notification>")?;
    let (_, summary) = task.split_once("<summary>")?;
    Some(summary.split_once("</summary>")?.0)
}
