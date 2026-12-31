//! Settle unfinished requests and calls from an interrupted turn.
use super::{Turn, notice};
use crate::{
    Error,
    entries::{self, RECOVERED, kinds::OUTPUT},
    model::partial,
    read::{self, Fact, RequestEnd},
    state::State,
    tools::Execution,
};
use serde_json::json;
use syzygy_runtime_contracts::{
    OutputChannel,
    session::{ToolRequest, blank},
};
use syzygy_runtime_storage::Query;

const INTERRUPTED: &str =
    "Execution was interrupted. Previously dispatched work may still be running.";

impl Turn<'_> {
    /// Seal what a dead turn left open, never repeating it: a model request
    /// ends interrupted with the output that became durable, a claimed call
    /// gets an interrupted result, and calls that never started are
    /// skipped. Nothing here wakes the conversation. A summary or evidence
    /// request that was cut off interrupted none of the conversation's own
    /// work, so its input stays pending and compaction is simply tried again.
    pub(super) fn recover(&mut self, state: &State) -> Result<(), Error> {
        let failure = json!({
            "kind": read::failures::INTERRUPTED,
            "message": "Model execution was interrupted.",
            "certainty": "unknown_outcome",
            "retry_safe": false,
        });
        let mut own = Vec::new();
        let interrupted_work = state
            .open_runs()
            .iter()
            .any(|run| run.start.purpose.is_none())
            || !state.open_calls().is_empty()
            || state.unstarted().is_some();
        for run in state.open_runs() {
            let invocation = &run.start.invocation;
            let mut end = RequestEnd::interrupted(invocation, read::Interrupt::Recovered);
            end.failure = Some(failure.clone().into());
            // A summary or evidence request leaves no reply behind.
            let (text, reasoning) = match run.start.purpose {
                None => self.fragments(invocation)?,
                Some(_) => Default::default(),
            };
            if !blank(&text) || !blank(&reasoning) {
                let message = partial(
                    invocation,
                    &run.start.profile,
                    &run.start.binding,
                    &text,
                    &reasoning,
                    Some(&failure),
                    false,
                )?;
                end.reply = Some(message.message_id().to_owned());
                own.push(self.model_message(&message)?);
            }
            own.push(entries::model_end(&end));
        }
        for claim in state.open_calls() {
            let request = ToolRequest::new(&claim.call_id, &claim.tool, "")?;
            let intent = self.engine.log().read(
                &Query::conversation(self.engine.workspace(), &self.conversation.id)
                    .ids(&[&entries::ids::intent(&claim.call_id)]),
            )?;
            let interrupted = Execution::interrupted(
                request.name(),
                intent.first().and_then(|e| e.body.as_str()),
            );
            own.push(self.receipt(&claim.reply, &request, &interrupted, true, false)?);
        }
        if let Some((reply, requests)) = state.unstarted() {
            for request in requests {
                let skipped = Execution::skipped(
                    "interrupted",
                    "tool call not started: execution was interrupted",
                    request.name(),
                );
                own.push(self.receipt(reply.id(), request, &skipped, false, false)?);
            }
        }
        if interrupted_work {
            let mut recovery = notice(
                format!("{RECOVERED}{}", state.newest),
                INTERRUPTED.into(),
                None,
            )?;
            // A workflow executor cannot leave its caller waiting forever
            // after sealing a dead request. Wake it on the recovery record
            // itself, never by reissuing an already claimed tool call.
            if crate::Agent::assignment(&self.conversation).is_some_and(|a| a.workflow.is_some())
                && !state.cancelled()
                && state
                    .runs
                    .last()
                    .is_some_and(|r| r.position > state.barrier())
            {
                recovery = recovery.with("wake", "true");
            }
            own.push(recovery);
        }
        self.write(&own, &[])
    }

    /// The output an invocation made durable, as (text, reasoning).
    fn fragments(&self, invocation: &str) -> Result<(String, String), Error> {
        let filter = [("invocation", invocation)];
        let query = Query::conversation(self.engine.workspace(), &self.conversation.id)
            .kinds(&[OUTPUT])
            .metadata(&filter);
        let (mut text, mut reasoning) = (String::new(), String::new());
        for entry in self.engine.log().read(&query)? {
            if let Some(Fact::Output(output)) = read::decode(&entry)? {
                match output.channel {
                    OutputChannel::Reasoning => reasoning.push_str(&output.text),
                    OutputChannel::Text => text.push_str(&output.text),
                }
            }
        }
        Ok((text, reasoning))
    }
}
