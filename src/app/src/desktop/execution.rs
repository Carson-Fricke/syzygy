use super::*;

impl Chat {
    pub(super) fn can_send(&self) -> bool {
        !self.loading()
            && (self.busy || !self.checking)
            && !self.configuring
            && !self.stopping
            && self.submitted.is_none()
            && (!self.busy || self.options.is_none())
            && !self.removed
    }
}

impl Desktop {
    /// Busy chats ask how to deliver the draft before running any input hooks.
    pub(super) fn send(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        let Some(destination) = self.destination(id) else {
            return;
        };
        self.focus_tab(id, cx);
        let selection = self.tabs.get_mut(&id).unwrap().send_menu.take();
        let tab = &self.tabs[&id];
        if !self.chats[self.active].can_send()
            || tab.checking_input.is_some()
            || !tab.images_ready()
            || tab
                .draft_target
                .as_ref()
                .is_some_and(|old| *old != destination)
        {
            return;
        }
        if tab.input.read(cx).value().trim().is_empty() {
            if let Destination::Chat(i) = destination
                && self.chats[i].resumable
                && !self.chats[i].busy
            {
                self.start(i, None, window, cx);
            }
            return;
        }
        if let Some(i) = destination.chat() {
            let chat = &self.chats[i];
            if !chat.can_send() {
                return;
            }
            if chat.busy && selection.is_none() {
                self.tabs.get_mut(&id).unwrap().send_menu = Some(SendMode::Steer);
                self.focus_input(window, cx);
                cx.notify();
                return;
            }
        }
        let mode = selection.unwrap_or(SendMode::Steer);
        let Some(mut prompt) = tab.prompt(cx) else {
            return;
        };
        if let Destination::Parent(_, name) = &destination {
            prompt.text = format!(
                "Regarding {name} ({}):\n{}",
                self.chats[self.active].id, prompt.text
            );
        }
        let filters = match self.store.input_filters() {
            Ok(filters) => filters,
            Err(e) => {
                self.chats[self.active].error = Some(e.to_string());
                cx.notify();
                return;
            }
        };
        if filters.is_empty() {
            self.send_checked(
                destination,
                filters.prepare(prompt).expect("no input hooks"),
                mode,
                window,
                cx,
            );
            return;
        }

        // Keep the unsent draft in the editor. Only approved text can become
        // a provisional turn, a sidebar title, a steering message or a log entry.
        let index = self.active;
        let draft = tab.input.read(cx).value();
        let images = tab.images.iter().map(|slot| slot.key).collect::<Vec<_>>();
        let message = prompt.id.clone();
        self.tabs.get_mut(&id).unwrap().checking_input = Some(message.clone());
        self.chats[index].error = None;
        let task = cx
            .background_executor()
            .spawn(async move { filters.prepare(prompt).map_err(|e| e.to_string()) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(tab) = this.tabs.get_mut(&id) else {
                    return;
                };
                if tab.checking_input.as_ref() != Some(&message) {
                    return;
                }
                tab.checking_input = None;
                cx.notify();
                if tab.input.read(cx).value() != draft
                    || tab.images.iter().map(|slot| slot.key).ne(images)
                    || this.focused != id
                    || this.active != index
                    || this.destination(id).as_ref() != Some(&destination)
                {
                    return;
                }
                match result {
                    Ok(prompt) => this.send_checked(destination, prompt, mode, window, cx),
                    Err(error) => this.chats[index].error = Some(error),
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn send_checked(
        &mut self,
        destination: Destination,
        prompt: PreparedPrompt,
        mode: SendMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = match &destination {
            Destination::Agent(i, term) => {
                self.steer_agent(*i, *term, prompt, window, cx);
                return;
            }
            Destination::Chat(i) | Destination::Parent(i, _) => *i,
        };
        let chat = &mut self.chats[index];
        if !chat.can_send() {
            return;
        }
        if chat.busy && mode == SendMode::Steer {
            match self.store.send_prompt(&chat.id, &prompt, None) {
                Ok(()) => {
                    chat.error = chat.refresh(&self.store).err().map(|e| e.to_string());
                    self.set_input(String::new(), window, cx);
                }
                Err(error) => chat.error = Some(error.to_string()),
            }
            cx.notify();
            return;
        }
        let submission = self.take_submission(
            destination,
            prompt.id.clone(),
            prompt.text.clone(),
            window,
            cx,
        );
        let outgoing = Outgoing { prompt, submission };
        if self.chats[index].busy {
            self.chats[index].queued.push_back(outgoing);
            cx.notify();
        } else {
            self.start(index, Some(outgoing), window, cx);
        }
    }

    /// Stop the running turn. A pending approval is denied so the turn can end.
    pub(super) fn stop(&mut self, index: usize, cx: &mut Context<Self>) {
        let chat = &mut self.chats[index];
        if chat.busy && !chat.stopping {
            let result = if chat.starting.as_ref().is_some_and(worker::Start::claim) {
                Ok(())
            } else {
                self.store.stop(&chat.id)
            };
            match result {
                Ok(()) => {
                    chat.stopping = true;
                    for pending in chat.approvals.drain(..) {
                        let _ = pending.answer.send(false);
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
        outgoing: Option<Outgoing>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chat = &mut self.chats[index];
        chat.error = None;
        chat.refresh.invalidate();
        chat.busy = true;
        chat.stopping = false;
        // A new message runs at once; resuming may first wait for a
        // continuation the transcript already shows.
        let prompt = outgoing.map(|outgoing| {
            chat.submitted = Some(outgoing.submission);
            outgoing.prompt
        });
        chat.starting = prompt.as_ref().map(|_| worker::Start::default());
        let request = Request {
            starting: chat.starting.clone(),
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
            self.receive(index, Update::Finished(Err(error.to_string())), window, cx);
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

    pub(super) fn take_submission(
        &mut self,
        target: Destination,
        message: String,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Submission {
        let tab = self.focused;
        let draft = self.tabs[&tab].input.read(cx).value().to_string();
        let images = std::mem::take(&mut self.tabs.get_mut(&tab).unwrap().images);
        self.clear_sent(tab, &draft, window, cx);
        Submission {
            message,
            prompt,
            tab,
            draft,
            images,
            target,
        }
    }

    pub(super) fn restore_submission(
        &mut self,
        index: usize,
        sent: Submission,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tabs.get_mut(&sent.tab)
            && tab.input.read(cx).value().is_empty()
        {
            tab.draft_target = Some(sent.target);
            tab.images = sent.images;
            tab.input
                .update(cx, |input, cx| input.set_value(sent.draft, window, cx));
        } else {
            self.chats[index].unsent.push_back(sent);
        }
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
                if let Some(child) = self.chats.iter().position(|c| c.id == id) {
                    self.request_refresh(child, false, cx);
                } else {
                    self.discover_children(cx);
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
            }
            Update::Output(delta) => {
                chat.transcript
                    .append_output(delta.channel, &delta.text, false, true);
            }
            Update::Approval(pending) => {
                if chat.stopping || !chat.busy {
                    let _ = pending.answer.send(false);
                } else {
                    chat.approvals.push_back(pending);
                    chat.review_approvals();
                }
            }
            Update::Finished(result) => {
                let completed = chat.busy && !chat.agent && chat.options.is_none();
                chat.busy = false;
                chat.starting = None;
                let stopped = std::mem::take(&mut chat.stopping);
                chat.approvals.clear();
                let refreshed = if chat.options.is_none() {
                    chat.refresh(&self.store).map_err(|e| e.to_string())
                } else {
                    Ok(())
                };
                chat.error = match (result, refreshed) {
                    (Err(error), _) | (_, Err(error)) => Some(error),
                    (Ok(Finish::Done), Ok(())) => None,
                    (Ok(Finish::Blocked(reason)), Ok(())) => Some(blocked_message(&reason)),
                };
                // Refresh first. An input can commit even when the provider
                // later fails or the worker loses the acknowledgement.
                let unconfirmed = chat.submitted.take();
                let interrupted = stopped || chat.error.is_some() || unconfirmed.is_some();
                let resume = !interrupted && chat.resumable;
                for tab in self.tabs.values_mut() {
                    if tab.draft_target.as_ref().and_then(Destination::chat) == Some(index) {
                        tab.send_menu = None;
                        if interrupted {
                            // A late hook result must not restart a stopped chat.
                            tab.checking_input = None;
                        }
                    }
                }
                if interrupted {
                    let queued = std::mem::take(&mut chat.queued);
                    for sent in unconfirmed
                        .into_iter()
                        .chain(queued.into_iter().map(|item| item.submission))
                    {
                        self.restore_submission(index, sent, window, cx);
                    }
                }
                self.discover_children(cx);
                // A message sent as the run ended still needs a turn.
                if resume {
                    self.start(index, None, window, cx);
                } else if completed && !interrupted {
                    self.offer_hooks(index, window, cx);
                    if let Some(outgoing) = self.chats[index].queued.pop_front() {
                        self.start(index, Some(outgoing), window, cx);
                    }
                }
                if completed && !stopped && !self.chats[index].busy {
                    self.settled(index, window, cx);
                }
                self.trim_transcripts(cx);
            }
        }
    }
}
