//! A reply's tool calls: claim each unstarted one, run it with the tools its
//! request offered, and record one result, or why it was skipped.

use super::*;
use std::{collections::BTreeSet, sync::Arc};

use serde_json::{Value, json};
use syzygy_runtime_contracts::{
    MessageDirection,
    session::{self, MessageContent, SessionMessage, ToolRequest},
};
use syzygy_runtime_storage::NewEntry;

use crate::{
    Append, Error, Kind, ToolContext,
    entries::{self, Meta, sources},
    host::answer,
    read::{Awaiting, CallStart},
    state::State,
    tools::{self, Execution},
    workflows::Dispatch,
};

#[derive(Clone, Copy)]
enum Skip {
    Terminal,
    Reconfigured,
    Cancelled,
    Stopped,
}

impl Turn<'_> {
    /// Claim and settle in reply order. Only adjacent independent handlers
    /// can execute together. A terminal result, stop or cancel skips the rest.
    pub(super) fn calls(&mut self, state: &State) -> Result<Next, Error> {
        let Some((reply, requests)) = state.unstarted() else {
            return Ok(Next::Continue);
        };
        let reply_id = reply.id().to_owned();
        let invocation = reply
            .result("invocation")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let mut skip = if state.cancelled() || self.seen.cancel {
            Some(Skip::Cancelled)
        } else if state.barrier() > reply.position() {
            Some(Skip::Stopped)
        } else if state.last_config_change > reply.position() {
            Some(Skip::Reconfigured)
        } else {
            None
        };
        // A reply's calls run with the tools its request offered when this
        // turn made the request; otherwise the host is asked again.
        let offered = self
            .offered
            .take()
            .filter(|(offered, _)| *offered == invocation)
            .map(|(_, tools)| tools);
        let through = state
            .runs
            .iter()
            .rev()
            .find(|run| run.start.invocation == invocation)
            .ok_or_else(|| Error::Invalid("missing request for call".into()))?
            .start
            .through;
        let refresh = (state.last_permission_change > through).then_some(state.newest);
        let tools = match (skip, offered.filter(|_| refresh.is_none())) {
            (None, Some(tools)) => Some(tools),
            (None, None) => match answer(self.engine.recover_tools(
                &self.conversation,
                through,
                refresh,
            ))? {
                Ok(tools) => Some(tools),
                // The batch waits, unclaimed, for its continuation.
                Err(failure) => return self.interrupted(state, failure),
            },
            (Some(_), _) => None,
        };
        let operator = state
            .pending_input()
            .any(|message| message.source == sources::OPERATOR);
        let mut signature = Vec::new();
        let mut structural = true;
        let mut remaining = requests.as_slice();
        while let Some(&first) = remaining.first() {
            if let Some(reason) = skip {
                structural = false;
                let entry = self.skipped(&reply_id, first, reason)?;
                self.write(&[entry], &[])?;
                remaining = &remaining[1..];
                continue;
            }
            let tools = tools.as_deref().expect("unskipped batch has tools");
            let count = syzygy_tool_dispatch::batch_len(remaining, |r| {
                tools::arguments(r.arguments()).is_some_and(|a| tools.independent(r.name(), &a))
            });
            let mut claimed = Vec::with_capacity(count);
            let mut interrupted = None;
            for &request in &remaining[..count] {
                let claim = CallStart {
                    call_id: request.id().to_owned(),
                    tool: request.name().to_owned(),
                    reply: reply_id.clone(),
                    invocation: invocation.clone(),
                };
                let mut context = self.context(&claim)?;
                context.assignment = request.assignment();
                if !self.claim(entries::call(&claim))? {
                    // Finish the claimed prefix before re-reading the policy
                    // for the unstarted suffix, or marking it skipped.
                    if self.dispatch == Dispatch::Blocked {
                        interrupted = Some(Next::End(Ended::Blocked));
                    } else if self.seen.permissions_changed
                        && !self.seen.reconfigured
                        && self.stopping().is_none()
                        && matches!(self.dispatch, Dispatch::Ready(_))
                    {
                        interrupted = Some(Next::Continue);
                    } else {
                        skip = Some(self.stopping().unwrap_or(if self.seen.reconfigured {
                            Skip::Reconfigured
                        } else {
                            Skip::Cancelled
                        }));
                    }
                    break;
                }
                claimed.push((request, context));
            }
            let results = syzygy_tool_dispatch::run_independent(&claimed, |(request, context)| {
                tools::execute(tools, request, context)
            });
            remaining = &remaining[claimed.len()..];
            for ((request, _), mut execution) in claimed.into_iter().zip(results) {
                self.outcome.calls += 1;
                if let Some(message) = execution.stop.take() {
                    // A lost worker's open claims are sealed on recovery.
                    return Err(Error::Host(message));
                }
                match &execution.invalid {
                    Some(violations) => {
                        signature.push((request.name().to_owned(), violations.clone()))
                    }
                    None => structural = false,
                }
                if execution.terminal {
                    let rest = remaining
                        .iter()
                        .map(|request| self.skipped(&reply_id, request, Skip::Terminal))
                        .collect::<Result<Vec<_>, _>>()?;
                    self.settle(&reply_id, request, execution, rest)?;
                    return Ok(Next::End(Ended::Completed));
                }
                self.settle(&reply_id, request, execution, Vec::new())?;
            }
            if let Some(next) = interrupted {
                return Ok(next);
            }
        }
        match self.stopping().or(skip) {
            Some(Skip::Cancelled) => return Ok(Next::End(Ended::Cancelled)),
            Some(Skip::Stopped) => return Ok(Next::End(Ended::Stopped)),
            Some(Skip::Terminal) => return Ok(Next::End(Ended::Completed)),
            None | Some(Skip::Reconfigured) => {}
        }
        // A batch of nothing but schema failures counts toward the loop
        // limit, unless the operator has spoken since.
        let signature = if structural && !operator && !self.seen.operator {
            signature
        } else {
            Vec::new()
        };
        let names: BTreeSet<String> = signature.iter().map(|(name, _)| name.clone()).collect();
        if self.policy.observe_tool_failures(signature) {
            let failure = json!({
                "kind": crate::read::failures::SCHEMA_LOOP,
                "message": SCHEMA_LOOP,
                "certainty": "not_started",
                "retry_safe": false,
                "tools": names,
            });
            let schedule = self.continuation(state, None);
            let covered = self.newest;
            return self.continue_later(state, failure, schedule, covered, Vec::new());
        }
        Ok(Next::Continue)
    }

    /// A stop or cancel this turn has seen.
    fn stopping(&self) -> Option<Skip> {
        match self.seen.interrupt() {
            Some(Interrupt::Cancelled) => Some(Skip::Cancelled),
            Some(Interrupt::Stopped) => Some(Skip::Stopped),
            _ => None,
        }
    }

    /// A call or evidence selection can proceed across unrelated input,
    /// unlike a provider request prepared from a specific conversation view.
    pub(crate) fn claim(&mut self, entry: NewEntry) -> Result<bool, Error> {
        loop {
            if self.stopping().is_some()
                || (entry.kind == CALL && (self.seen.reconfigured || self.seen.permissions_changed))
                || matches!(self.dispatch, Dispatch::Closed | Dispatch::Blocked)
            {
                return Ok(false);
            }
            if self.try_claim(&entry)? {
                return Ok(true);
            }
        }
    }

    /// The result for a call that never ran.
    fn skipped(
        &self,
        reply_id: &str,
        request: &ToolRequest,
        skip: Skip,
    ) -> Result<NewEntry, Error> {
        let (kind, message) = match skip {
            Skip::Terminal => ("skipped", "tool call skipped after terminal completion"),
            Skip::Cancelled => ("cancelled", "tool call cancelled before execution"),
            Skip::Stopped => ("stopped", "tool call stopped before execution"),
            Skip::Reconfigured => (
                "skipped",
                "Settings changed before execution. Request this tool again if still needed.",
            ),
        };
        let skipped = Execution::skipped(kind, message, request.name());
        self.receipt(reply_id, request, &skipped, false, false)
    }

    /// Record a call's result, what it did, its pending return, its entries
    /// for other conversations and `rest` in one append.
    fn settle(
        &mut self,
        reply_id: &str,
        request: &ToolRequest,
        execution: Execution,
        rest: Vec<NewEntry>,
    ) -> Result<(), Error> {
        let mut execution = execution;
        self.engine.bound_tool_text(&mut execution)?;
        execution.parts = self.engine.store_parts(execution.parts)?;
        let wake = !execution.terminal;
        let mut own = vec![self.receipt(reply_id, request, &execution, true, wake)?];
        for (n, effect) in execution.effects.iter().enumerate() {
            own.push(entries::effect(request.id(), request.name(), n + 1, effect));
        }
        if let Some(pending) = &execution.pending {
            own.push(entries::pending(&Awaiting {
                handle: pending.handle.clone(),
                kind: pending.kind.clone(),
                call_id: Some(request.id().to_owned()),
                tool: Some(request.name().to_owned()),
                detail: pending.detail.clone(),
            }));
        }
        let mut others: Vec<Append> = Vec::new();
        for append in execution.appends {
            if append.conversation == self.conversation.id {
                own.extend(append.entries);
            } else if let Some(merged) = others
                .iter_mut()
                .find(|other| other.conversation == append.conversation)
            {
                merged.entries.extend(append.entries);
            } else {
                others.push(append);
            }
        }
        own.extend(rest);
        self.write(&own, &others)
    }

    /// The result message for one request.
    pub(super) fn receipt(
        &self,
        reply_id: &str,
        request: &ToolRequest,
        execution: &Execution,
        claimed: bool,
        wake: bool,
    ) -> Result<NewEntry, Error> {
        let (text, result) = tools::receipt(request.name(), execution);
        let correlation = session::correlation(reply_id, request.id(), request.name())?;
        let content = MessageContent::new(
            text,
            sources::TOOL,
            Some(correlation),
            Some(result),
            Vec::new(),
        )?;
        let message = SessionMessage::new(
            entries::result_id(request.id()),
            MessageDirection::Incoming,
            Arc::new(content),
            0,
        )?;
        entries::message(
            &message,
            &Value::Null,
            Meta {
                source: sources::TOOL,
                actor: None,
                wake,
                answers: claimed.then(|| entries::call_id(request.id())),
            },
        )
    }

    fn context(&mut self, claim: &CallStart) -> Result<ToolContext, Error> {
        let (chat, workflow) = self.scope()?;
        let conversation = &self.conversation;
        Ok(ToolContext {
            assignment: None,
            engine: self.engine.clone(),
            workspace: conversation.workspace.clone(),
            chat,
            conversation: conversation.id.clone(),
            kind: conversation.kind,
            agent: (conversation.kind == Kind::Agent).then(|| conversation.id.clone()),
            workflow,
            actor: conversation.metadata.get("actor").cloned(),
            invocation: claim.invocation.clone(),
            request_message: claim.reply.clone(),
            call_id: claim.call_id.clone(),
            tool: claim.tool.clone(),
            idempotency_key: format!(
                "{}:{}:{}",
                conversation.workspace, conversation.id, claim.call_id
            ),
        })
    }

    /// The root conversation and the nearest workflow run.
    fn scope(&mut self) -> Result<(String, Option<String>), Error> {
        if let Some(scope) = &self.scope {
            return Ok(scope.clone());
        }
        let mut current = self.conversation.clone();
        let mut workflow = None;
        for _ in 0..256 {
            if workflow.is_none() && current.kind == Kind::Workflow {
                workflow = Some(current.id.clone());
            }
            let Some(parent) = current.parent.clone() else {
                let scope = (current.id, workflow);
                self.scope = Some(scope.clone());
                return Ok(scope);
            };
            current = self.engine.conversation(&parent)?;
        }
        Err(Error::Invalid("conversations nest too deeply".into()))
    }
}
