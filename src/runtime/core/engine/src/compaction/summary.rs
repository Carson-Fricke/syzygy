//! Build, audit and validate a checkpoint before installing it.
use super::*;

impl Turn<'_> {
    /// Summarise the plan's span with the conversation's own model,
    /// then install the checkpoint if the summary is valid and the
    /// request shrinks.
    pub(super) fn summarize(
        &mut self,
        state: &State,
        summary: Summary<'_, '_>,
    ) -> Result<Next, Error> {
        let engine = self.engine;
        let host = engine.host();
        let policy = &summary.context.compaction.policy;
        let model = summary.model;
        let focus = summary.requested.focus.as_str();
        let row_count = summary.plan.span.len() + usize::from(!focus.is_empty());
        let limit = policy.window_tokens.saturating_sub(policy.summary_tokens);
        let (anchor, through, last) = summary.plan.boundary.clone();
        let (history, options, measured) = self.summary_request(state, &summary, limit)?;
        if measured.usage >= limit {
            let failure = failure("context_capacity", SPAN_TOO_LARGE);
            return self.overflow(state, failure, Vec::new());
        }
        let n = state.checkpoints.len() + 1;
        let mut start = RequestStart {
            contract: summary.context.contract.cloned(),
            invocation: crate::entries::ids::invocation(self.newest + 1),
            through,
            snapshot: measured.snapshot,
            profile: model.profile.clone(),
            binding: summary.context.binding.clone(),
            purpose: Some(SUMMARY.into()),
            detail: Some(json!({
                "checkpoint": n,
                "rows": row_count,
                "requests": summary.requested.ids,
                "focus": focus,
            })),
            audit: model.provider.audit(&history, &options),
        };
        if !self.start_model(&mut start)? {
            return Ok(Next::Continue);
        }
        let mut invocation = Invocation::new(&start);
        let declared_tools = !options.tools.is_empty()
            || !options.typed_tools.is_empty()
            || !options.provider_tools.is_empty();
        let streamed = self.stream(
            &mut invocation,
            Arc::clone(&model.provider),
            history,
            options,
        )?;
        // A terminal frame can arrive before the stream's next control poll.
        // A committed stop must win over validation, recovery and checkpointing.
        self.observe()?;
        if let Some(interrupt @ (Interrupt::Stopped | Interrupt::Cancelled)) = self.seen.interrupt()
        {
            return self.abandon(&start.invocation, interrupt);
        }
        let mut reply = match streamed {
            Streamed::Completed(reply) => reply,
            Streamed::Interrupted(interrupt) => {
                return self.abandon(&start.invocation, interrupt);
            }
            Streamed::Failed(error) => {
                let mut end =
                    RequestEnd::failed(&start.invocation, &error, provider_failure(&error));
                end.detail = invocation.partial_detail();
                let failure = failure(
                    "compaction_failed",
                    format!("The checkpoint summary request failed: {error}."),
                );
                return self.finish_failure(
                    state,
                    state.newest,
                    error,
                    end,
                    Vec::new(),
                    Some(failure),
                );
            }
        };
        let mut end = RequestEnd::new(&start.invocation, RequestOutcome::Completed);
        end.usage = reply.usage.as_deref().copied();
        if !reply.replay.is_null() {
            end.evidence = Some(std::mem::take(&mut reply.replay));
        }
        let size = host.estimate_tokens(&Value::String(reply.text.clone()).to_string());
        let reason = if !reply.calls.is_empty() {
            Some("tool_requests")
        } else if size > policy.summary_tokens {
            Some("oversized")
        } else {
            None
        };
        if let Some(reason) = reason {
            let rejected = rejection(reason, &reply, size, policy.summary_tokens);
            if reason == "tool_requests" && declared_tools {
                // Retry at the normal request boundary. No checkpoint, input
                // consumption or tool dispatch is allowed for this reply.
                end.outcome = RequestOutcome::Failed;
                end.failure = Some(rejected.into());
                self.write(&[entries::model_end(&end)], &[])?;
                return Ok(Next::Continue);
            }
            return self.reject(state, end, rejected, None);
        }
        let focus = if focus.is_empty() {
            reply.text.as_str()
        } else {
            focus
        };
        let mut retained = self.select(&summary.plan, &start.invocation, focus, policy)?;
        retained.extend(summary.plan.kept.iter().cloned());
        let order = Order::new(state);
        let mut checkpoint = CompactionCheckpoint {
            n,
            summary: reply.text.clone(),
            tools_used: state
                .messages
                .iter()
                .filter(|m| order.key(m) <= (anchor, through))
                .flat_map(|m| m.message.content().requests())
                .map(|call| call.name().to_owned())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect(),
            transcript: None,
            through,
            anchor,
            message: last,
            retained,
            reserved: reserved(state, &order, (anchor, through)),
            requests: summary.requested.ids.clone(),
            focus: summary.requested.focus.clone(),
            invocation: start.invocation.clone(),
            position: 0,
        };
        let origin = Origin(summary.context.binding, summary.context.contract);
        let view = context::assemble_view(
            state,
            Some(&checkpoint),
            state.newest,
            origin,
            host,
            summary.context.profile,
            summary.context.added,
        )?;
        let after = context::estimate(host, &view, summary.options);
        if after >= summary.usage {
            // A checkpoint the model asked for that would not help is
            // declined quietly while the request still fits; at capacity
            // there is nothing left to try.
            let fits = after < policy.input_limit();
            let declined = (!summary.at_capacity && fits).then(|| summary.requested.ids.clone());
            let rejected = rejection("not_smaller", &reply, size, policy.summary_tokens);
            return self.reject(state, end, rejected, declined);
        }
        if let Some(interrupt @ (Interrupt::Stopped | Interrupt::Cancelled)) = self.seen.interrupt()
        {
            return self.abandon(&start.invocation, interrupt);
        }
        if summary.context.profile.summary_options().export_transcript {
            checkpoint.transcript =
                host.checkpoint_transcript(self.engine, &self.conversation.id, through);
        }
        end.detail = Some(json!({
            "checkpoint": n,
            "requests": checkpoint.requests,
            "estimated_input_tokens": {"before": summary.usage, "after": after},
        }));
        self.write(
            &[entries::model_end(&end), entries::checkpoint(&checkpoint)],
            &[],
        )?;
        Ok(Next::Continue)
    }

    /// End a summary request that steering, a stop or a cancel cut off. It
    /// leaves no reply behind; steering goes on with the new input.
    fn abandon(&mut self, invocation: &str, interrupt: Interrupt) -> Result<Next, Error> {
        let end = RequestEnd::interrupted(invocation, interrupt.into());
        self.write(&[entries::model_end(&end)], &[])?;
        Ok(match interrupt {
            Interrupt::Steered | Interrupt::Reconfigured => Next::Continue,
            Interrupt::Stopped => Next::End(Ended::Stopped),
            Interrupt::Cancelled => Next::End(Ended::Cancelled),
        })
    }

    /// Audit a summary that failed validation. A declined request is
    /// settled and the turn goes on; otherwise the failure is shown, without
    /// the rejected reply, which stays in the audit alone.
    fn reject(
        &mut self,
        state: &State,
        mut end: RequestEnd,
        rejected: Value,
        declined: Option<Vec<String>>,
    ) -> Result<Next, Error> {
        let reason = rejected["validation_reason"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let shown = if reason == "not_smaller" {
            failure("context_capacity", NOT_SMALLER)
        } else {
            let mut shown = failure(
                "compaction_failed",
                rejected["message"].as_str().unwrap_or_default(),
            );
            shown["validation_reason"] = reason.into();
            shown
        };
        end.outcome = RequestOutcome::Failed;
        end.failure = Some(rejected.into());
        if let Some(requests) = declined {
            end.detail = Some(json!({"requests": requests}));
            self.write(&[entries::model_end(&end)], &[])?;
            return Ok(Next::Continue);
        }
        self.overflow(state, shown, vec![entries::model_end(&end)])
    }

    /// Fail visibly: a notice the model and the operator read, and a
    /// `blocked` status that holds the conversation until input past what
    /// this attempt read arrives. Nothing is retired, truncated or retried.
    pub(crate) fn overflow(
        &mut self,
        state: &State,
        failure: Value,
        mut own: Vec<NewEntry>,
    ) -> Result<Next, Error> {
        let n = state.statuses.len() + 1;
        let notice_id = format!("notice:status:{n}");
        let message = failure
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut result = Map::new();
        result.insert("failure".into(), failure.clone());
        own.push(notice(
            notice_id.clone(),
            format!("Reply interrupted: {message}"),
            Some(result),
        )?);
        own.push(entries::status(
            n,
            json!({"state": "blocked", "position": state.newest, "failure": failure, "notice": notice_id}),
        ));
        self.write(&own, &[])?;
        Ok(Next::End(Ended::Blocked))
    }
}

impl Turn<'_> {
    fn summary_request(
        &self,
        state: &State,
        summary: &Summary<'_, '_>,
        limit: usize,
    ) -> Result<(Vec<ModelItem>, RequestOptions, context::Measurement), Error> {
        let host = self.engine.host();
        let policy = &summary.context.compaction.policy;
        let model = summary.model;
        let focus = summary.requested.focus.as_str();
        let (anchor, through, _) = summary.plan.boundary;
        let capabilities = &model
            .options
            .provider_model
            .as_ref()
            .expect("admitted model")
            .support;
        // If the provider ignored the tool restriction for this span, use
        // the lean transcript. It declares no tools, so it cannot retry again.
        let without_tools = state.audits.last().is_some_and(|run| {
            run.start.purpose.as_deref() == Some(SUMMARY)
                && run.start.through == through
                && run
                    .end
                    .as_ref()
                    .and_then(|(_, end)| end.failure.as_ref())
                    .is_some_and(|f| f.detail["validation_reason"] == "tool_requests")
        });
        if summary.context.profile.summary_options().inline
            && capabilities.tool_choice
            && !without_tools
        {
            let added = summary.context.added;
            let mut history = context::assemble_matching(
                state,
                state.checkpoints.last(),
                Origin(summary.context.binding, summary.context.contract),
                host,
                summary.context.profile,
                &added[..added.partition_point(|(at, _)| *at <= through)],
                |order, message| order.key(message) <= (anchor, through),
            )?;
            let mut prompt = summary.context.compaction.instructions.clone();
            if !focus.is_empty() {
                prompt.push_str(&format!("\n\nAdditional focus: {focus}"));
            }
            history.push(ModelItem::user(prompt));
            let mut options = summary.options.clone();
            options.summarizing = true;
            options.tool_choice = ToolChoice::None;
            let measured = context::measure(Some(host), &history, &options);
            if measured.usage < limit {
                return Ok((history, options, measured));
            }
        }
        let (history, options) = {
            let mut rows: Vec<_> = summary
                .plan
                .span
                .iter()
                .map(|unit| unit.row(host))
                .collect();
            if !focus.is_empty() {
                rows.push(synthetic(
                    "compaction-focus",
                    "incoming",
                    FOCUS,
                    sources::RUNTIME,
                    json!({"compaction_focus":focus}),
                ));
            }
            let history = vec![ModelItem::user(canonical_json(&json!({"transcript":rows})))];
            let options = RequestOptions {
                context_management: false,
                presentation: Default::default(),
                summarizing: true,
                provider_model: model.options.provider_model.clone(),
                typed_tools: Default::default(),
                provider_tools: vec![],
                cancellation: None,
                instructions: Some(summary.context.compaction.instructions.clone()),
                tools: Vec::new(),
                tool_choice: if capabilities.tool_choice {
                    ToolChoice::None
                } else {
                    ToolChoice::Auto
                },
                max_output_tokens: capabilities
                    .max_output_tokens
                    .then(|| u32::try_from(policy.summary_tokens).unwrap_or(u32::MAX)),
                output_format: None,
                reasoning_effort: model.options.reasoning_effort.clone(),
                fast: model.options.fast,
                files: None,
            };
            (history, options)
        };
        let measured = context::measure(Some(host), &history, &options);
        Ok((history, options, measured))
    }
}
