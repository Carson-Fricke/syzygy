//! What the model, the operator and an exported transcript read for the
//! messages, results and notices in a chat.

use std::time::SystemTime;

use runtime::{
    contracts::session::{MessageContent, SessionMessage},
    engine::read::{Event, Fact, Failure, Notice, NoticeKind},
};
use serde_json::Value;

/// How the agent reads an incoming message: operator input and runtime
/// notices as their text, and a tool result as what the tool reported.
pub(crate) fn render(message: &SessionMessage) -> String {
    let content = message.content();
    if let Some(report) = syzygy_harness::codex::report(content)
        .or_else(|| syzygy_harness::claude_code::delegation::report(content))
    {
        return report;
    }
    if content.correlation().is_some() {
        tool_output(content)
    } else {
        content.text().to_owned()
    }
}

/// Code mode stores the script header and emitted parts separately. Display
/// both without adding a second copy of the parts to model replay.
pub(crate) fn display_result(message: &runtime::engine::StoredMessage) -> String {
    let mut output =
        runtime::contracts::model::ToolOutput::text(tool_output(message.message.content()));
    output.parts.extend(message.parts());
    output.to_text()
}

/// What a tool reported, as the harness's own tools send it: its whole
/// output, or its failure's message, with a warning when the failure may
/// have left effects behind.
pub(super) fn tool_output(content: &MessageContent) -> String {
    let field = |key: &str| content.result().and_then(|result| result.get(key));
    if field("ok") == Some(&Value::Bool(true)) {
        let text = field("text").and_then(Value::as_str);
        return text.unwrap_or(content.text()).to_owned();
    }
    let failure = field("failure");
    let detail = |key: &str| failure.and_then(|failure| failure.get(key));
    let message = detail("message").and_then(Value::as_str);
    let mut error = message.unwrap_or(content.text()).to_owned();
    if detail("certainty").is_some_and(|certainty| certainty == "unknown_outcome") {
        error.push_str(UNKNOWN_OUTCOME);
    }
    error
}

/// The warning after a failure whose effects are unknown.
pub(super) const UNKNOWN_OUTCOME: &str =
    "\n(The call may have taken effect before it failed: check before trying it again.)";

/// An automatic retry a runtime notice announces.
pub(crate) struct Retry {
    pub reason: String,
    /// Seconds until it starts.
    pub seconds: f64,
    /// A later continuation rather than an immediate retry.
    pub later: bool,
}

/// What a failure says went wrong.
pub(super) fn reason(failure: Option<&Failure>) -> &str {
    failure
        .map(|failure| failure.message.as_str())
        .filter(|message| !message.is_empty())
        .unwrap_or("the model request failed")
}

/// The retry `notice` announces, if it is one that runs without the
/// operator.
pub(crate) fn retrying(notice: &Notice) -> Option<Retry> {
    match &notice.kind {
        NoticeKind::Recovery { delay, failure, .. } => Some(Retry {
            reason: reason(failure.as_ref()).to_owned(),
            seconds: delay.as_secs_f64().ceil(),
            later: false,
        }),
        NoticeKind::Continuation {
            at,
            failure: Some(failure),
            ..
        } if failure.recoverable => {
            let left = at.duration_since(SystemTime::now()).unwrap_or_default();
            Some(Retry {
                reason: reason(Some(failure)).to_owned(),
                seconds: left.as_secs_f64().ceil(),
                later: true,
            })
        }
        _ => None,
    }
}

// Export only visible conversation content. Provider replay, account settings,
// configuration events and private reasoning stay in the durable store.
pub(super) fn record_message(
    out: &mut std::fs::File,
    event: &Event,
    child: bool,
) -> std::io::Result<()> {
    use serde_json::json;
    use std::io::Write;
    let (role, content) = match &event.fact {
        Fact::Input(input) => ("user", json!(render(&input.message))),
        Fact::Reply(reply) => {
            let mut blocks = Vec::new();
            if !reply.text().is_empty() {
                blocks.push(json!({"type":"text","text":reply.text()}));
            }
            for call in &reply.calls {
                let input = serde_json::from_str::<Value>(&call.arguments)
                    .unwrap_or_else(|_| json!(call.arguments));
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
