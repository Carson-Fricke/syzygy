//! Settle the request with a completed reply, interruption or typed failure.
use super::*;

impl Turn<'_> {
    /// Commit the reply against the snapshot it answered, unless operator
    /// input, a stop or a cancel landed since.
    pub(super) fn complete(
        &mut self,
        state: &State,
        mut invocation: Invocation,
        mut reply: ModelReply,
    ) -> Result<Next, Error> {
        // checked_stream verifies the supplied history. Also check calls
        // from the conversation's retired history before dispatch.
        let used = state.requested();
        let filtered = invocation.filter.is_some();
        if reply
            .calls
            .iter()
            .any(|call| used.contains(call.call_id.as_str()))
        {
            return self.fail(
                state,
                invocation,
                ProviderError::invalid("provider reused a tool call identity")
                    .with_usage(reply.usage.as_deref().copied())
                    .with_evidence(if filtered { Value::Null } else { reply.replay }),
            );
        }
        if let Some(filter) = invocation.filter.take() {
            self.observe()?;
            if let Some(interrupt) = self.seen.interrupt() {
                return self.interrupt(invocation, None, interrupt);
            }
            let result = filter(&reply.text);
            self.observe()?;
            if let Some(interrupt) = self.seen.interrupt() {
                return self.interrupt(invocation, None, interrupt);
            }
            match result {
                Ok(text) if text != reply.text => {
                    reply.text = text;
                    // Provider-native replay can contain the original words.
                    // Use canonical text and the original structured calls.
                    reply.replay = Value::Null;
                }
                Ok(_) => {}
                Err(message) => {
                    let failure = json!({"kind":read::failures::REPLY_BLOCKED, "message":message});
                    let mut end = RequestEnd::new(&invocation.id, RequestOutcome::Failed);
                    end.usage = reply.usage.as_deref().copied();
                    end.blocked = true;
                    end.failure = Some(failure.clone().into());
                    return self.block(
                        state,
                        invocation.through,
                        failure,
                        vec![entries::model_end(&end)],
                    );
                }
            }
        }
        let message = reply_message(&invocation, &reply)?;
        let mut end = RequestEnd::new(&invocation.id, RequestOutcome::Completed);
        end.usage = reply.usage.as_deref().copied();
        end.reply = Some(message.message_id().to_owned());
        let own = [self.model_message(&message)?, entries::model_end(&end)];
        if filtered && !reply.text.is_empty() {
            self.engine.host().output(
                &self.conversation,
                &invocation.id,
                &OutputDelta {
                    channel: OutputChannel::Text,
                    text: reply.text.clone(),
                },
            );
        }
        loop {
            if let Some(interrupt) = self.seen.interrupt() {
                return self.interrupt(invocation, Some(&reply), interrupt);
            }
            match self.try_write(&own, &[]) {
                Ok(true) => break,
                Ok(false) => {}
                Err(error) => return Err(self.unrecorded(&invocation, error)),
            }
        }
        self.policy.provider_succeeded();
        Ok(Next::Continue)
    }

    /// A reply the log refused ends its request interrupted, when the log
    /// still takes entries, rather than leaving it open for recovery. It is
    /// not retried: whether the reply could ever land is unknown.
    fn unrecorded(&mut self, invocation: &Invocation, error: Error) -> Error {
        if matches!(error, Error::Lost | Error::NotFound(_)) {
            return error;
        }
        let mut end = RequestEnd::interrupted(&invocation.id, read::Interrupt::Unrecorded);
        end.failure = Some(Failure::from(json!({
            "kind": read::failures::UNRECORDED,
            "message": format!("The reply could not be recorded: {error}."),
            "certainty": "unknown_outcome",
            "retry_safe": false,
        })));
        // The request stays open for recovery if this write fails too.
        let _ = self.write(&[entries::model_end(&end)], &[]);
        error
    }

    /// Seal what arrived as an interrupted reply.
    pub(super) fn interrupt(
        &mut self,
        invocation: Invocation,
        reply: Option<&ModelReply>,
        interrupt: Interrupt,
    ) -> Result<Next, Error> {
        let mut end = RequestEnd::interrupted(&invocation.id, interrupt.into());
        end.usage = reply.and_then(|reply| reply.usage.as_deref()).copied();
        let next = match interrupt {
            Interrupt::Reconfigured => {
                // Audit the abandoned request without replaying its partial reply.
                end.detail = invocation.partial_detail();
                self.write(&[entries::model_end(&end)], &[])?;
                return Ok(Next::Continue);
            }
            Interrupt::Steered => Next::Continue,
            Interrupt::Stopped => Next::End(crate::Ended::Stopped),
            Interrupt::Cancelled => Next::End(crate::Ended::Cancelled),
        };
        let message = partial(
            &invocation.id,
            &invocation.profile,
            &invocation.binding,
            reply.map_or(invocation.text(), |reply| reply.text.as_str()),
            invocation.reasoning(),
            None,
            !matches!(interrupt, Interrupt::Steered),
        )?;
        end.reply = Some(message.message_id().to_owned());
        let own = [self.model_message(&message)?, entries::model_end(&end)];
        self.write(&own, &[])?;
        Ok(next)
    }

    pub(super) fn fail(
        &mut self,
        state: &State,
        invocation: Invocation,
        error: ProviderError,
    ) -> Result<Next, Error> {
        // A stop or cancel that landed while the request ran ends it, even
        // when the stream failed before the turn looked. One landing after
        // this look still wins: a failure is due only for a request that
        // started after the newest stop.
        self.observe()?;
        if let Some(
            interrupt @ (Interrupt::Stopped | Interrupt::Cancelled | Interrupt::Reconfigured),
        ) = self.seen.interrupt()
        {
            return self.interrupt(invocation, None, interrupt);
        }
        let failure = provider_failure(&error);
        let mut own = Vec::new();
        let mut end = RequestEnd::failed(&invocation.id, &error, failure.clone());
        if !blank(invocation.text()) || !blank(invocation.reasoning()) {
            let message = partial(
                &invocation.id,
                &invocation.profile,
                &invocation.binding,
                invocation.text(),
                invocation.reasoning(),
                Some(&failure),
                false,
            )?;
            end.reply = Some(message.message_id().to_owned());
            own.push(self.model_message(&message)?);
        }
        self.finish_failure(state, invocation.through, error, end, own, None)
    }

    /// Summary failures have no partial reply or recovery prompt. Keep their
    /// pending input intact and report their own diagnostic on a block.
    pub(crate) fn finish_failure(
        &mut self,
        state: &State,
        covered: u64,
        error: ProviderError,
        mut end: RequestEnd,
        mut own: Vec<syzygy_runtime_storage::NewEntry>,
        summary_failure: Option<Value>,
    ) -> Result<Next, Error> {
        let more = self.outcome.requests < self.engine.settings().max_iterations;
        let failure = end.failure.as_ref().expect("failed request").detail.clone();
        let purpose = if summary_failure.is_some() {
            Purpose::Summary
        } else {
            Purpose::Reply
        };
        match self.policy.provider_recovery(&error, purpose, more) {
            Recovery::Fault => {
                end.blocked = true;
                own.push(entries::model_end(&end));
                self.halt(state, covered, failure, own)?;
                Err(Error::Host(error.message))
            }
            Recovery::Retry {
                delay,
                attempt,
                limit,
            } => {
                end.recovery = Some(attempt);
                end.retry_at = Some(self.engine.later(delay));
                own.push(entries::model_end(&end));
                if summary_failure.is_none() {
                    own.push(recovery_notice(
                        &end.invocation,
                        &failure,
                        delay,
                        attempt,
                        limit,
                    )?);
                }
                self.write(&own, &[])?;
                Ok(Next::Sleep(delay))
            }
            Recovery::Block => {
                end.blocked = true;
                own.push(entries::model_end(&end));
                match summary_failure {
                    Some(reason) => self.overflow(state, reason, own),
                    None => self.block(state, covered, failure, own),
                }
            }
            Recovery::Schedule => {
                let (attempt, at) = self.continuation(state, error.retry_after());
                end.continuation = Some(attempt);
                end.retry_at = Some(at);
                own.push(entries::model_end(&end));
                self.continue_later(state, failure, (attempt, at), covered, own)
            }
        }
    }
}

/// The outgoing message for a completed reply. Its result keeps what a
/// later request needs to replay it: the invocation, the host profile, the
/// provider's reply id and native replay evidence, the reasoning, and each
/// call's namespace and input kind.
fn reply_message(invocation: &Invocation, reply: &ModelReply) -> Result<SessionMessage, Error> {
    let requests = reply
        .calls
        .iter()
        .map(|call| {
            let arguments = match &call.input {
                ToolInput::Function { arguments } => arguments,
                ToolInput::Custom { input } => input,
            };
            ToolRequest::new(
                call.call_id.as_str(),
                call.name.as_str(),
                arguments.as_str(),
            )
            .map(|request| request.with_assignment(call.assignment))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut result = Map::new();
    result.insert("invocation".into(), invocation.id.clone().into());
    result.insert("profile".into(), invocation.profile.clone().into());
    result.insert("reply".into(), reply.id.clone().into());
    result.insert(
        "native".into(),
        json!({"binding":invocation.binding,"contract":invocation.contract,"data":reply.replay}),
    );
    if !invocation.reasoning().is_empty() {
        result.insert("reasoning".into(), invocation.reasoning().into());
    }
    let shaped = |call: &ToolCall| {
        call.namespace.is_some() || matches!(call.input, ToolInput::Custom { .. })
    };
    if reply.calls.iter().any(shaped) {
        let calls = reply
            .calls
            .iter()
            .map(|call| json!({"namespace": call.namespace, "custom": matches!(call.input, ToolInput::Custom { .. })}))
            .collect();
        result.insert("calls".into(), Value::Array(calls));
    }
    let content = MessageContent::new(
        reply.text.as_str(),
        REPLY_SOURCE,
        None,
        Some(result),
        requests,
    )?;
    Ok(SessionMessage::new(
        entries::reply_id(&invocation.id),
        MessageDirection::Outgoing,
        Arc::new(content),
        0,
    )?)
}

/// An interrupted reply: what streamed before it was cut off, by operator
/// steering, a stop, a provider failure or a dead worker.
pub(crate) fn partial(
    invocation: &str,
    profile: &str,
    binding: &syzygy_runtime_contracts::model::ProviderBinding,
    text: &str,
    reasoning: &str,
    failure: Option<&Value>,
    stopped: bool,
) -> Result<SessionMessage, Error> {
    let fallback = if failure.is_some() {
        "Model generation interrupted by provider failure."
    } else if stopped {
        "Model turn stopped before it completed."
    } else {
        "Model turn interrupted by new operator input."
    };
    let mut result = Map::new();
    result.insert("invocation".into(), invocation.into());
    result.insert("profile".into(), profile.into());
    result.insert("native".into(), json!({"binding":binding,"data":null}));
    result.insert("reasoning".into(), reasoning.into());
    result.insert("interrupted".into(), true.into());
    if let Some(failure) = failure {
        result.insert("failure".into(), failure.clone());
    }
    if stopped {
        result.insert("stopped".into(), true.into());
    }
    let body = if blank(text) { fallback } else { text };
    let content = MessageContent::new(body, REPLY_SOURCE, None, Some(result), Vec::new())?;
    Ok(SessionMessage::new(
        entries::reply_id(invocation),
        MessageDirection::Outgoing,
        Arc::new(content),
        0,
    )?)
}

/// A provider failure in FCA's shape.
pub(crate) fn provider_failure(error: &ProviderError) -> Value {
    if error.kind == ErrorKind::Fault {
        return json!({
            "kind": read::failures::FAULT,
            "message": error.message,
            "certainty": "unknown_outcome",
            "retry_safe": false,
        });
    }
    let unreachable = error.disconnected;
    let mut failure = Map::new();
    let kind = match error.kind {
        ErrorKind::Filtered => read::failures::FILTERED,
        ErrorKind::Truncated => read::failures::TRUNCATED,
        _ if unreachable => read::failures::UNREACHABLE,
        _ => read::failures::REJECTED,
    };
    failure.insert("kind".into(), kind.into());
    failure.insert("message".into(), error.message.clone().into());
    let certainty = if unreachable {
        "unknown_outcome"
    } else {
        "observed_failure"
    };
    failure.insert("certainty".into(), certainty.into());
    failure.insert("retry_safe".into(), false.into());
    if !unreachable {
        failure.insert("status".into(), error.status.into());
    }
    if let Some(retry_after) = error.retry_after() {
        failure.insert("retry_after".into(), retry_after.as_secs_f64().into());
    }
    failure.insert("recoverable".into(), error.is_transient().into());
    Value::Object(failure)
}

fn recovery_notice(
    invocation: &str,
    failure: &Value,
    delay: Duration,
    attempt: usize,
    limit: usize,
) -> Result<syzygy_runtime_storage::NewEntry, Error> {
    let seconds = delay.as_secs_f64();
    let text = if failure["kind"] == read::failures::TRUNCATED {
        format!("{TRUNCATED} Retrying in {seconds}s (recovery {attempt}/{limit}).")
    } else {
        format!(
            "Model provider interrupted generation. Automatically continuing this agent in {seconds}s (recovery {attempt}/{limit})."
        )
    };
    let mut result = Map::new();
    result.insert(
        "providerRecovery".into(),
        json!({"invocationId": invocation, "attempt": attempt, "delaySeconds": seconds, "failure": failure}),
    );
    notice(format!("notice:recovery:{invocation}"), text, Some(result))
}
