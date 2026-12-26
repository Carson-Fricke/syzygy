use super::*;

impl Desktop {
    /// Send the composed message. While a turn runs, the message steers it:
    /// the running request ends at its next boundary and the turn goes on
    /// with the new message. Without a message, resume unfinished work.
    pub(super) fn send(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_tab(id, cx);
        let tab = &self.tabs[&id];
        let mut text = tab.input.read(cx).value().to_string();
        let destination = self.destination(id);
        if tab
            .draft_target
            .as_ref()
            .is_some_and(|old| *old != destination)
        {
            return;
        }
        let index = match destination {
            Destination::Chat(i) => i,
            Destination::Agent(i) => {
                if !text.trim().is_empty() {
                    self.steer_agent(i, text, window, cx)
                }
                return;
            }
            Destination::Run(i) => {
                if text.trim().is_empty() {
                    return;
                }
                let result = self.store.engine().steer_workflow(
                    &self.chats[i].id,
                    runtime::engine::Steering {
                        id: Uuid::new_v4().to_string(),
                        text,
                        data: Value::Null,
                        actor: Some("operator".into()),
                    },
                );
                match result {
                    Ok(_) => {
                        self.set_input(String::new(), window, cx);
                        self.chats[i].error = None;
                    }
                    Err(e) => self.chats[i].error = Some(e.to_string()),
                }
                cx.notify();
                return;
            }
            Destination::Parent(i, name) => {
                if text.trim().is_empty() || self.chats[i].agent || self.chats[i].workflow.is_some()
                {
                    return;
                }
                text = format!("Regarding {name} ({}):\n{text}", self.chats[self.active].id);
                i
            }
        };
        let chat = &mut self.chats[index];
        if chat.configuring || (chat.busy && chat.options.is_some()) || chat.removed {
            return;
        }
        if chat.busy {
            if !text.trim().is_empty() {
                let id = Uuid::new_v4().to_string();
                let sent = self.store.engine().send(&chat.id, &id, &text, Value::Null);
                match sent
                    .map_err(|e| e.to_string())
                    .and_then(|_| chat.refresh(&self.store).map_err(|e| e.to_string()))
                {
                    Ok(()) => {
                        self.set_input(String::new(), window, cx);
                    }
                    Err(error) => chat.error = Some(error),
                }
            }
            cx.notify();
            return;
        }
        let prompt = if text.trim().is_empty() {
            if !chat.resumable {
                return;
            }
            None
        } else {
            Some((Uuid::new_v4().to_string(), text))
        };
        self.start(index, prompt, window, cx);
    }

    /// Stop the running turn. A pending approval is denied so the turn can end.
    pub(super) fn stop(&mut self, index: usize, cx: &mut Context<Self>) {
        let chat = &mut self.chats[index];
        if chat.busy && !chat.stopping {
            match self.store.stop(&chat.id) {
                Ok(()) => {
                    chat.stopping = true;
                    for (_, _, answer) in chat.approvals.drain(..) {
                        let _ = answer.send(false);
                    }
                }
                Err(error) => chat.error = Some(error.to_string()),
            }
        }
        cx.notify();
    }

    pub(super) fn start(
        &mut self,
        index: usize,
        prompt: Option<(String, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chat = &mut self.chats[index];
        chat.error = None;
        chat.busy = true;
        chat.stopping = false;
        // A new message runs at once; resuming may first wait for a
        // continuation the transcript already shows.
        if prompt.is_some() {
            chat.transcript.retry = None;
        }
        chat.submitted = prompt.as_ref().map(|(id, _)| {
            (
                id.clone(),
                self.focused,
                self.tabs[&self.focused].input.read(cx).value().to_string(),
            )
        });
        let request = Request {
            chats: Arc::clone(&self.store),
            home: self.home.clone(),
            chat: chat.id.clone(),
            draft: chat
                .options
                .clone()
                .map(|options| (options, chat.config.clone())),
            prompt,
        };
        let (updates, receiver) = async_channel::unbounded();
        let worker = std::thread::Builder::new()
            .name("syzygy-turn".into())
            .spawn(move || {
                let result = request.run(&updates).map_err(|e| e.to_string());
                let _ = updates.send_blocking(Update::Finished(result));
            });
        if let Err(error) = worker {
            chat.busy = false;
            chat.submitted = None;
            chat.error = Some(error.to_string());
            cx.notify();
            return;
        }
        for tab in self.tabs.values_mut().filter(|t| t.page.index == index) {
            tab.jumped_to = None;
        }
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(first) = receiver.recv().await {
                if this
                    .update_in(cx, |this, window, cx| {
                        let follow = this.following();
                        // Bound each UI update, even with a producer that never pauses.
                        for event in std::iter::once(first)
                            .chain(std::iter::from_fn(|| receiver.try_recv().ok()))
                            .take(512)
                        {
                            this.receive(index, event, window, cx);
                        }
                        this.follow(&follow);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
                // Deliver the first fragment immediately, then coalesce bursts
                // into one redraw per frame instead of repainting per token.
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(16))
                    .await;
            }
        })
        .detach();
        if self.active == index {
            self.tabs[&self.focused].scroll_to_bottom()
        }
        cx.notify();
    }

    pub(super) fn receive(
        &mut self,
        index: usize,
        event: Update,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chat = &mut self.chats[index];
        match event {
            Update::Created => {
                chat.options = None;
                if let Err(error) = chat.load(&self.store) {
                    chat.error = Some(error.to_string());
                }
                self.save_layout();
            }
            Update::Changed(id) if id != chat.id => {
                let find = |chats: &[Chat]| chats.iter().position(|chat| chat.id == id);
                let mut agent = find(&self.chats);
                if agent.is_none() && sidebar::sync_children(&self.store, &mut self.chats).is_ok() {
                    agent = find(&self.chats);
                }

                if let Some(agent) = agent.filter(|agent| self.showing(*agent)) {
                    let agent = &mut self.chats[agent];
                    if let Err(error) = agent.refresh(&self.store) {
                        agent.error = Some(error.to_string());
                    }
                }
            }
            Update::Changed(_) | Update::Committed(_) => {
                match event {
                    Update::Committed(event) if event.position <= chat.transcript.position + 1 => {
                        chat.apply_event(&event);
                    }
                    _ => {
                        // Recovery, startup, or an external writer filled a gap.
                        if let Err(error) = chat.refresh(&self.store) {
                            chat.error = Some(error.to_string());
                        }
                    }
                }
                if let Some((message, _, _)) = &chat.submitted
                    && chat.transcript.turns.iter().any(|turn| turn.id == *message)
                {
                    let (_, id, sent) = chat.submitted.take().unwrap();
                    self.clear_sent(id, &sent, window, cx);
                }
            }
            Update::Output(delta) => {
                chat.transcript.retry = None;
                if let Some(turn) = chat
                    .transcript
                    .streaming()
                    .filter(|turn| turn.summary.is_none())
                {
                    match delta.channel {
                        OutputChannel::Text => turn.partial.push_str(&delta.text),
                        OutputChannel::Reasoning => turn.thinking.push_str(&delta.text),
                    }
                }
            }
            Update::Approval { preview, answer } => {
                if chat.stopping || !chat.busy {
                    let _ = answer.send(false);
                } else {
                    chat.approvals
                        .push_back((uuid::Uuid::new_v4(), preview, answer));
                }
            }
            Update::Finished(result) => {
                chat.busy = false;
                chat.stopping = false;
                chat.approvals.clear();
                chat.submitted = None;
                let refreshed = if chat.options.is_none() {
                    chat.refresh(&self.store).map_err(|e| e.to_string())
                } else {
                    Ok(())
                };
                chat.transcript.retry = None;
                chat.error = match (result, refreshed) {
                    (Err(error), _) | (_, Err(error)) => Some(error),
                    (Ok(Finish::Done), Ok(())) => None,
                    (Ok(Finish::Paused), Ok(())) => Some(PAUSED.into()),
                    (Ok(Finish::Blocked(reason)), Ok(())) => Some(blocked_message(&reason)),
                    (Ok(Finish::Failed(reason)), Ok(())) => Some(reason),
                };
                let resume = chat.error.is_none() && chat.resumable;
                if let Err(error) = sidebar::sync_children(&self.store, &mut self.chats) {
                    self.chats[index]
                        .error
                        .get_or_insert_with(|| error.to_string());
                }
                // A message sent as the run ended still needs a turn.
                if resume {
                    self.start(index, None, window, cx);
                }
            }
        }
    }
}
