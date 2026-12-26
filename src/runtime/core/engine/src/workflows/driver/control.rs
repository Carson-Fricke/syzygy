use super::*;

impl Engine {
    /// Start a queued or stopped run.
    pub fn start_workflow(&self, run: &str) -> Result<(), Error> {
        self.open_run(run, "started")?;
        let id = fresh("start");
        let entry = entries::control(&id, "start", json!({"action": "start", "detail": null}));
        self.log().append(
            self.workspace(),
            &[Write {
                conversation: run,
                after: None,
                entries: &[entry],
            }],
        )?;
        Ok(())
    }

    /// Stop a run at its next phase boundary: phases already entered go on,
    /// and no new phase is entered until it starts again.
    pub fn stop_workflow(&self, run: &str) -> Result<(), Error> {
        self.open_run(run, "stopped")?;
        self.control(run, crate::Control::new(crate::Action::Stop))
    }

    /// Fail a run that has not finished, with a reason for its caller.
    pub fn fail_workflow(&self, run: &str, reason: &str) -> Result<(), Error> {
        let mut body = Map::new();
        body.insert("reason".into(), reason.into());
        self.finish_workflow(run, false, body)
    }

    /// End a run that has not finished, completed or failed, without a
    /// terminal phase: its `finished` entry carries `detail`, its caller
    /// hears how it ended and its open agents are cancelled. A run that
    /// already ended is left as it is.
    pub fn finish_workflow(
        &self,
        run: &str,
        completed: bool,
        detail: Map<String, Value>,
    ) -> Result<(), Error> {
        Ledger::load(self, run)?;
        let end = if completed {
            Lifecycle::Completed
        } else {
            Lifecycle::Failed
        };
        finish(self, run, end, detail, None)
    }

    /// Complete an agent's workflow phase as its completion tool does: only
    /// the phase's root agent may, for its current attempt, with a
    /// completion derived under the run's current steering epoch that the
    /// extension, the phase's required fields and its routes accept. The
    /// epoch the completion was derived under is `epoch` when the host knows
    /// it, else that the agent had seen as of the model request
    /// `invocation`, else every steering it received. The completion lands
    /// with the agent's end and its result in one append. Returns the
    /// accepted fields (status, phase, attempt, route and result) or why the
    /// completion was rejected.
    pub fn complete_phase(
        &self,
        agent: &str,
        completion: &Value,
        invocation: Option<&str>,
        epoch: Option<u64>,
    ) -> Result<Result<Map<String, Value>, String>, Error> {
        let agent = self.conversation(agent)?;
        let Some(binding) = Agent::assignment(&agent)
            .and_then(|spec| spec.workflow)
            .filter(|binding| binding.executor)
        else {
            return Ok(Err(
                "phase completion requires the phase's root agent".into()
            ));
        };
        if !completion
            .as_object()
            .is_some_and(|fields| !fields.is_empty())
        {
            return Ok(Err("completion must be a non-empty JSON object".into()));
        }
        let derived = match (epoch, invocation) {
            (Some(epoch), _) => Derived::Epoch(epoch),
            (None, Some(invocation)) => Derived::Through(covered_by(self, &agent.id, invocation)?),
            (None, None) => Derived::Through(None),
        };
        loop {
            match accept(self, &agent, &binding, completion, derived)? {
                Acceptance::Accepted(fields) => return Ok(Ok(fields)),
                Acceptance::Rejected(reason) => return Ok(Err(reason)),
                Acceptance::Retry => {}
            }
        }
    }
}

impl Engine {
    /// Inspect the committed workflow frontier without entering the phase,
    /// resolving instructions or invoking any participant. Call on a paused host.
    pub fn before_phase(&self, run: &str, phase: &str, attempt: u64) -> Result<bool, Error> {
        let ledger = Ledger::load(self, run)?;
        if attempt == 0 {
            return Err(Error::Invalid("attempts start at one".into()));
        }
        if ledger.next_attempt(phase) > attempt {
            return Err(Error::Conflict(format!(
                "phase {phase} attempt {attempt} already entered"
            )));
        }
        Ok(ledger.next_attempt(phase) == attempt
            && matches!(next(self, &ledger)?, Step::Enter{phase: next_phase, ..} if next_phase == phase))
    }
}
