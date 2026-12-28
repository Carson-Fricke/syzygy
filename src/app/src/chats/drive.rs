use super::*;

impl Chats {
    /// Run the chat's turns with `run`, after sending `input` (its id and
    /// text) if there is one, until nothing is left to do now. A continuation
    /// the engine schedules after a temporary provider failure is waited for;
    /// new input or a stop ends the wait.
    pub(crate) fn drive(
        &self,
        chat: &str,
        run: Run,
        input: Option<(String, String)>,
    ) -> Result<Finish, Error> {
        // A resumed conversation keeps its recorded environment except for
        // the date. Only journal a delta when the local day actually changes.
        let today = syzygy_local_tools::environment::today();
        let update = self
            .engine
            .with_configuration_at(chat, u64::MAX, |current| {
                (current.last_request.is_some() && current.facts.date != today)
                    .then(|| (current.position, current.facts.clone()))
            })?;
        if let Some((position, mut facts)) = update {
            facts.date = today;
            self.engine.record_facts(chat, position, facts)?;
        }
        if let Some((id, text)) = input {
            let _open = Open::new(&self.runs, chat, run.clone());
            self.submit(chat, &id, &text)?;
        }
        self.advance(chat, &run)
    }

    /// Only operator input can request a direct launch. Check the resolved
    /// grants here, including restrictions such as plan mode.
    pub(crate) fn submit(&self, chat: &str, id: &str, text: &str) -> Result<(), Error> {
        use syzygy_app_definitions::workflows;
        if let Some(launch) = workflows::command(text) {
            let allowed = self
                .engine
                .with_configuration_at(chat, u64::MAX, |current| {
                    current
                        .effective
                        .resolved
                        .application_tools
                        .iter()
                        .any(|t| t == workflows::LAUNCH)
                })?;
            if !allowed {
                return Err(Error::Invalid(format!(
                    "This chat cannot launch workflows. Select {} and Apply, or enable Launch workflows outside Plan mode, then resend.",
                    launch.definition
                )));
            }
            self.engine.launch_command(chat, id, text, launch)?;
        } else {
            self.engine.send(chat, id, text, Value::Null)?;
        }
        Ok(())
    }

    /// Launch after the child and its parent's wait have committed together.
    /// A foreground call still blocks on its result. For background calls the
    /// parent keeps streaming and calling tools while the children work.
    fn turn(&self, chat: &str, run: &Run) -> Result<(Turned, Finish), Error> {
        if self.engine.conversation(chat)?.kind == runtime::engine::Kind::Workflow
            || run.initial.config.delegates().is_empty()
        {
            let _open = Open::new(&self.runs, chat, run.clone());
            return Ok((self.engine.turn(chat)?, Finish::Done));
        }
        let (send, launched) = mpsc::channel::<String>();
        let observe = run.observe.clone();
        let parent = chat.to_owned();
        let current = Run {
            observe: Arc::new(move |event| {
                observe(event);
                if event.conversation == parent
                    && let Fact::Awaiting(wait) = &event.fact
                    && wait.kind == "agent"
                    && wait.detail.get("request_message").is_none()
                {
                    let id = wait.handle.split('#').next().unwrap_or_default();
                    let _ = send.send(id.to_owned());
                }
            }),
            ..run.clone()
        };
        thread::scope(|scope| {
            let workers = scope.spawn(move || {
                let mut running = Vec::new();
                for id in launched {
                    running.push(scope.spawn(move || self.delegate(&id, run)));
                }
                join_agents(running)
            });
            let result = {
                let _open = Open::new(&self.runs, chat, current);
                self.engine.turn(chat)
            };
            let finish = workers
                .join()
                .map_err(|_| Error::Invalid("agent dispatcher panicked".into()))??;
            Ok((result?, finish))
        })
    }

    fn advance(&self, chat: &str, run: &Run) -> Result<Finish, Error> {
        loop {
            match self.engine.activity(chat)? {
                Activity::Runnable | Activity::InFlight => match self.turn(chat, run)? {
                    (_, finish) if finish != Finish::Done => return Ok(finish),
                    (Turned::Busy, _) => {
                        return Err(Error::Conflict(
                            "this chat is running in another process".into(),
                        ));
                    }
                    (Turned::Ran(outcome), _) => match outcome.ended {
                        Ended::Yielded => return Ok(Finish::Paused),
                        Ended::Scheduled(_) => {
                            let (reason, recoverable) = self.failure(chat)?;
                            if !recoverable {
                                return Ok(Finish::Failed(reason));
                            }
                        }
                        _ => {}
                    },
                },
                Activity::Scheduled(_) => self.wait(chat)?,
                Activity::Blocked => return Ok(Finish::Blocked(self.failure(chat)?.0)),
                Activity::Waiting => {
                    let due = self.engine.ready_agents(chat)?;
                    if due.is_empty() {
                        return Ok(Finish::Done);
                    }
                    let finish = thread::scope(|scope| {
                        join_agents(
                            due.iter()
                                .map(|agent| scope.spawn(|| self.delegate(agent, run)))
                                .collect(),
                        )
                    })?;
                    if finish != Finish::Done {
                        return Ok(finish);
                    }
                }
                _ => return Ok(Finish::Done),
            }
        }
    }

    /// Interrupted tasks come back through the same path as new ones.
    fn delegate(&self, agent: &str, run: &Run) -> Result<Finish, Error> {
        let child = self.engine.conversation(agent)?;
        if child.kind == runtime::engine::Kind::Workflow {
            return self.advance(agent, run);
        }
        let session = if let Some(spec) = runtime::engine::Agent::assignment(&child)
            && let Some(scope) = &spec.workflow
        {
            if let Some(config) = self.engine.current_configuration(agent)? {
                Session::of(&config)
            } else {
                let mut session = run.initial.clone();
                let mut config = spec.config;
                let permissions = config.values()?.permissions.min(session.facts.permissions);
                if config.values()?.permissions != permissions {
                    config = config.with_permissions(permissions)?;
                }
                session.facts.permissions = permissions;
                if let Some(provider) = config
                    .spec()
                    .metadata
                    .get("workflow_provider")
                    .and_then(Value::as_str)
                    && session.account.provider != provider
                {
                    session.account = self
                        .home
                        .account(provider)
                        .map_err(|e| Error::Invalid(format!("workflow {}: {e}", scope.run)))?;
                }
                session.config = config;
                session
            }
        } else {
            Session::of(&self.settings(agent)?)
        };
        let shared = {
            let parent = run.provider.lock().unwrap_or_else(PoisonError::into_inner);
            (parent.matches(&session) && !parent.transport.conversation_scoped())
                .then(|| parent.transport.clone())
        };
        #[cfg(test)]
        let shared =
            shared.or_else(|| self.home.transports.get(&session.account.provider).cloned());
        let provider = match shared {
            Some(transport) => transport,
            None => session
                .open(&self.home.accounts, agent)
                .map_err(|error| Error::Invalid(error.to_string()))?,
        };
        let mut quiet = Run {
            initial: session.clone(),
            provider: Arc::new(Mutex::new(OpenProvider::new(&session, provider))),
            output: Arc::new(|_| {}),
            ..run.clone()
        };
        self.record_agent(agent, &mut quiet)?;
        let finish = self.advance(agent, &quiet)?;
        let (Finish::Blocked(reason) | Finish::Failed(reason)) = &finish else {
            return Ok(finish);
        };
        // The operator can't answer for it, so whoever asked hears why.
        let failure = serde_json::json!({"error": reason});
        self.engine.end_agent(agent, false, failure)?;
        Ok(Finish::Done)
    }

    fn record_agent(&self, agent: &str, run: &mut Run) -> Result<(), Error> {
        let child = self.engine.conversation(agent)?;
        let Some(parent) = child.parent else {
            return Ok(());
        };
        let handle = if child.term > 1 {
            format!("{agent}#{}", child.term)
        } else {
            agent.to_owned()
        };
        let Some(path) = self.events(&parent, 0)?.into_iter().rev().find_map(|e| {
            let Fact::Awaiting(wait) = e.fact else {
                return None;
            };
            if wait.handle != handle {
                return None;
            }
            wait.detail.get("output_file")?.as_str().map(PathBuf::from)
        }) else {
            return Ok(());
        };
        if path.parent() != Some(tasks().as_path()) || path.is_symlink() {
            return Err(Error::Invalid("invalid agent transcript path".into()));
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
            .map_err(|e| Error::Invalid(e.to_string()))?;
        for event in self.events(agent, 0)? {
            record_message(&mut file, &event, true).map_err(|e| Error::Invalid(e.to_string()))?;
        }
        let file = Mutex::new(file);
        let observe = run.observe.clone();
        let id = agent.to_owned();
        run.observe = Arc::new(move |event| {
            if event.conversation == id {
                let mut out = file.lock().unwrap_or_else(PoisonError::into_inner);
                if let Err(e) = record_message(&mut out, event, true) {
                    eprintln!("Could not write agent transcript: {e}");
                }
            }
            observe(event)
        });
        Ok(())
    }

    /// The failure the chat's newest status records, and whether automatic
    /// retry may fix it.
    pub(super) fn failure(&self, chat: &str) -> Result<(String, bool), Error> {
        let failure = match self.engine.status(chat)? {
            Some(Status::Retry { failure, .. } | Status::Blocked { failure, .. }) => failure,
            _ => None,
        };
        let message = reason(failure.as_ref());
        let reason = match &failure {
            Some(failure) if failure.kind == failures::FILTERED => {
                format!("The provider filtered the response. {message}")
            }
            Some(Failure {
                status: Some(status),
                ..
            }) => format!("{message} (HTTP {status})"),
            _ => message.to_owned(),
        };
        Ok((reason, failure.is_some_and(|failure| failure.recoverable)))
    }

    /// Wait while the chat waits for a scheduled continuation. Anything that
    /// lands in the chat, such as new input or a stop, ends the wait early.
    fn wait(&self, chat: &str) -> Result<(), Error> {
        let mut watch = self.engine.watch()?;
        while let Activity::Scheduled(at) = self.engine.activity(chat)? {
            let left = at.duration_since(SystemTime::now()).unwrap_or_default();
            let deadline = Instant::now() + left;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                let changed = watch.wait(left.min(Duration::from_secs(1)))?;
                if changed.iter().any(|changed| changed.conversation == chat) {
                    break;
                }
            }
        }
        Ok(())
    }
}

fn join_agents(
    running: Vec<thread::ScopedJoinHandle<'_, Result<Finish, Error>>>,
) -> Result<Finish, Error> {
    let mut result = Ok(Finish::Done);
    for worker in running {
        let finish = worker
            .join()
            .unwrap_or_else(|_| Err(Error::Invalid("an agent's turn panicked".into())));
        if matches!(result, Ok(Finish::Done)) || finish.is_err() {
            result = finish;
        }
    }
    result
}
