//! Visibility and parent delivery are shared by the local agent profiles.
use runtime::{
    contracts::session::MessageContent,
    engine::{Agent, Participant, ToolContext, ToolError, ToolOutcome, sources},
};
pub(crate) fn children(ctx: &ToolContext) -> Result<Vec<Agent>, ToolError> {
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

pub(crate) enum RecipientError {
    Missing,
    Ambiguous,
    Lookup(ToolError),
}
impl From<RecipientError> for ToolError {
    fn from(error: RecipientError) -> Self {
        match error {
            RecipientError::Missing => "No active child with that name or ID.".into(),
            RecipientError::Ambiguous => {
                "Several active agents have that name. Use the agent ID.".into()
            }
            RecipientError::Lookup(e) => e,
        }
    }
}
pub(crate) fn recipient(
    ctx: &ToolContext,
    name: &str,
    resume: bool,
) -> Result<String, RecipientError> {
    let mut agents = children(ctx).map_err(RecipientError::Lookup)?;
    agents.retain(|a| resume || !a.status.terminal());
    if let Some(agent) = agents.iter().find(|a| a.id == name) {
        return Ok(agent.id.clone());
    }
    let mut matches = agents.into_iter().filter(|a| a.config.spec().name == name);
    let Some(agent) = matches.next() else {
        return Err(RecipientError::Missing);
    };
    if matches.next().is_some() {
        return Err(RecipientError::Ambiguous);
    }
    Ok(agent.id)
}

pub(crate) fn parent(
    ctx: &ToolContext,
    data: serde_json::Value,
    text: impl FnOnce(&str) -> String,
    receipt: &str,
) -> Result<ToolOutcome, ToolError> {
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
        let target = ctx
            .engine
            .configuration_at(parent, u64::MAX)
            .map_err(|e| e.to_string())?;
        if !target.effective.accepts_delivery(&data) {
            return Err("A different destination requires a fresh plaintext task.".into());
        }
        let message = runtime::contracts::session::SessionMessage::new(
            format!("child-message-{}", ctx.idempotency_key),
            MessageDirection::Incoming,
            std::sync::Arc::new(
                MessageContent::new(text(&caller.id), sources::AGENT, None, None, Vec::new())
                    .map_err(|e| e.to_string())?,
            ),
            0,
        )
        .map_err(|e| e.to_string())?;
        let append = Append::delivery(
            parent,
            &Delivery::new(message, sources::AGENT)
                .actor(&caller.id)
                .data(data),
        )
        .map_err(|e| e.to_string())?;
        return Ok(ToolOutcome::ok(receipt).with_append(append));
    }

    Err("Agent has no reachable parent".into())
}
