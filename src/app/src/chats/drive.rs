use super::*;
use runtime::{contracts::model::Part, engine::Delivery};

impl Chats {
    /// Use the same file references for initial input, steering and agents.
    pub(crate) fn send_prompt(
        &self,
        chat: &str,
        prompt: &PreparedPrompt,
        term: Option<u64>,
    ) -> Result<(), Error> {
        let mut stored = Vec::new();
        let result = (|| {
            let mut parts = Vec::with_capacity(prompt.images.len());
            for image in &prompt.images {
                let file = self
                    .engine
                    .store_file(&image.bytes, image.media_type, None)?;
                stored.push(file.sha256.clone());
                parts.push(Part::File(file));
            }
            let mut message = Delivery::operator(&prompt.id, &prompt.text, parts)?;
            message.term = term;
            self.engine.deliver(chat, message)?;
            Ok(())
        })();
        if result.is_err() && !stored.is_empty() {
            let _ = self.engine.forget_files(stored.iter().map(String::as_str));
        }
        result
    }

    pub(crate) fn claim_driver(&self, chat: &str) -> Result<Option<runtime::storage::Hold>, Error> {
        Ok(self
            .engine
            .log()
            .hold_in(self.engine.workspace(), &format!("syzygy:driver:{chat}"))?)
    }

    /// Run the chat's turns with `run`, after sending `input` if there
    /// is one, until nothing is left to do now. A continuation
    /// the engine schedules after a temporary provider failure is waited for;
    /// new input or a stop ends the wait.
    pub(crate) fn drive(
        &self,
        chat: &str,
        run: Run,
        input: Option<Prompt>,
    ) -> Result<Finish, Error> {
        let input = match input
            .map(|prompt| self.input_filters()?.prepare(prompt))
            .transpose()
        {
            Ok(input) => input,
            Err(Error::Invalid(message)) => return Ok(Finish::Blocked(message)),
            Err(error) => return Err(error),
        };
        self.drive_with_start(chat, run, input, || Ok(()))
    }

    /// Hand control to the caller after input is durable but before any
    /// model or tool work can start. A stop written earlier than the input
    /// would let that input wake the chat again.
    pub(crate) fn drive_with_start(
        &self,
        chat: &str,
        run: Run,
        input: Option<PreparedPrompt>,
        ready: impl FnOnce() -> Result<(), Error>,
    ) -> Result<Finish, Error> {
        // A turn hold ends between requests and while waiting for children.
        // Only one app may drive the complete tree across those gaps.
        let _driver = self
            .claim_driver(chat)?
            .ok_or_else(|| Error::Conflict("this chat is running in another process".into()))?;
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
        if let Some(prompt) = input {
            let _open = Open::new(&self.runs, chat, run.clone());
            self.send_prompt(chat, &prompt, None)?;
        }
        ready()?;
        self.advance(chat, &run)
    }

    /// Launch after the child and its parent's wait have committed together.
    /// A foreground call still blocks on its result. For background calls the
    /// parent keeps streaming and calling tools while the children work.
    fn turn(&self, chat: &str, run: &Run) -> Result<(Turned, Finish), Error> {
        // This worker is dedicated to the conversation. Release the hold at
        // each yield, then immediately recheck the durable state. Keep the
        // provider and dispatcher live without joining background agents.
        let run_ready = |current| {
            let _open = Open::new(&self.runs, chat, current);
            loop {
                match self.engine.turn(chat)? {
                    Turned::Ran(outcome) if outcome.ended == Ended::Yielded => continue,
                    result => return Ok::<_, Error>(result),
                }
            }
        };
        // The workflow driver advances its own frontier. A chat may launch
        // one even when it cannot delegate directly to any other agent.
        let config = &run.initial.config;
        if self.engine.conversation(chat)?.kind == runtime::engine::Kind::Workflow
            || (config.delegates().is_empty()
                && !syzygy_app_definitions::workflows::can_launch(config))
        {
            return Ok((run_ready(run.clone())?, Finish::Done));
        }
        let (send, launched) = mpsc::channel::<String>();
        let observe = run.observe.clone();
        let parent = chat.to_owned();
        let current = Run {
            observe: Arc::new(move |event| {
                observe(event);
                if event.conversation == parent
                    && let Fact::Awaiting(wait) = &event.fact
                    && matches!(wait.kind.as_str(), "agent" | "workflow")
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
            let result = run_ready(current);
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
                    (Turned::Ran(_), _) => {}
                },
                Activity::Scheduled(_) => self.wait(chat)?,
                Activity::Blocked => return Ok(Finish::Blocked(self.failure(chat)?)),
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
        let Finish::Blocked(reason) = &finish else {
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
                if let Err(e) = record_message(&mut *out, event, true) {
                    eprintln!("Could not write agent transcript: {e}");
                }
            }
            observe(event)
        });
        Ok(())
    }

    /// The failure the chat's newest status records.
    pub(super) fn failure(&self, chat: &str) -> Result<String, Error> {
        let failure = match self.engine.status(chat)? {
            Some(Status::Blocked { failure, .. }) => failure,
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
        Ok(reason)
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
