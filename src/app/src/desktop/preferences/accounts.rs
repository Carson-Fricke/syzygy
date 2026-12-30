use super::*;
use providers::Connection;

impl Desktop {
    fn select_provider(&mut self, id: &'static str, w: &mut Window, cx: &mut Context<Self>) {
        let page = &mut self.settings_page;
        page.provider = Some(id);
        page.message = None;
        page.error = None;
        page.key = providers::key_source(id).map(|_| {
            cx.new(|cx| {
                InputState::new(w, cx)
                    .masked(true)
                    .placeholder("API key for this session")
            })
        });
        cx.notify()
    }

    fn provider_action(
        &mut self,
        id: &'static str,
        action: Option<Connection>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_page.busy.is_some() {
            return;
        }
        self.settings_page.busy = Some(id);
        self.settings_page.error = None;
        self.settings_page.message = None;
        let accounts = self.home.accounts.clone();
        let disconnect = matches!(action, Some(Connection::Disconnect));
        let (urls, receiver) = async_channel::bounded::<String>(1);
        cx.spawn_in(w, async move |this, cx| {
            if let Ok(url) = receiver.recv().await {
                let _ = this.update(cx, |_, cx| cx.open_url(&url));
            }
        })
        .detach();
        let task = cx.background_executor().spawn(async move {
            if let Some(action) = action {
                providers::change_connection(id, &accounts, action, |url| {
                    urls.send_blocking(url.to_owned())
                        .map_err(|_| std::io::Error::other("Browser unavailable"))
                })
                .map_err(|e| e.to_string())?;
            }
            if disconnect {
                Ok(None)
            } else {
                providers::models(id, &accounts)
                    .map(Some)
                    .map_err(|e| e.to_string())
            }
        });
        cx.spawn_in(w, async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let page = &mut this.settings_page;
                page.busy = None;
                page.connected.insert(id, this.home.account(id).is_ok());
                this.lists.remove(id);
                let name = providers::label(id);
                let message = match result {
                    Ok(Some(models)) => {
                        let count = models.len();
                        this.lists.insert(id, Listing::Ready(models));
                        format!("{name} · {count} models listed")
                    }
                    Ok(None) => format!("{name} disconnected"),
                    Err(e) => {
                        this.lists.insert(id, Listing::Failed(e.clone()));
                        format!("{name} · {e}")
                    }
                };
                if page.section == Section::Providers {
                    if matches!(this.lists.get(id), Some(Listing::Failed(_))) {
                        page.error = Some(message);
                    } else {
                        page.message = Some(message);
                    }
                    if page.provider == Some(id) {
                        page.key = None;
                        page.provider = None;
                    }
                }
                if !disconnect {
                    this.chats[this.active].prepare(&this.home)
                }
                cx.notify()
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn provider_settings(&self, cx: &mut Context<Self>) -> Div {
        let page = &self.settings_page;
        let busy = page.busy.is_some();
        let mut view = stack().gap_3().p_5();
        if let Some(id) = page.provider {
            let connected = page.connected.get(id) == Some(&true);
            let source = providers::key_source(id);
            let (method, description) = match id {
                "chatgpt" => (
                    "Sign in with ChatGPT",
                    "Continue sign-in in your default browser. Return here when you finish.",
                ),
                "codex" => (
                    "Link Codex CLI",
                    "Link your existing Codex account. Run codex login first if the CLI is signed out.",
                ),
                "claude-subscription" => (
                    "Link Claude Code",
                    "Use your existing Claude Code sign-in. Run claude auth login first if needed.",
                ),
                _ => (
                    "Use session key",
                    "The key is kept in memory until you remove it or quit Syzygy.",
                ),
            };
            view = view
                .child(
                    row()
                        .gap_3()
                        .flex_wrap()
                        .child(heading(providers::label(id)).flex_1())
                        .child(
                            Button::new("providers-all")
                                .ghost()
                                .small()
                                .icon(IconName::ArrowLeft)
                                .label("All providers")
                                .on_click(cx.listener(|this, _, w, cx| this.settings_back(w, cx))),
                        ),
                )
                .child(note(description));
            if let Some((env, temporary)) = &source {
                view = view.child(note(format!(
                    "For use across restarts, set {env} before starting Syzygy."
                )));
                if *temporary {
                    view = view.child(note(
                        "A session key is active. Removing it restores the environment setting.",
                    ));
                }
            }
            if let Some(key) = &page.key {
                view = view.child(Input::new(key))
            }
            let mut actions = row().flex_wrap().gap_2().child(
                Button::new("provider-connect")
                    .small()
                    .primary()
                    .disabled(busy)
                    .label(if busy { "Working…" } else { method })
                    .on_click(cx.listener(move |this, _, w, cx| {
                        let key = this
                            .settings_page
                            .key
                            .as_ref()
                            .map(|key| key.read(cx).value().to_string());
                        this.provider_action(id, Some(Connection::Connect(key)), w, cx)
                    })),
            );
            if connected {
                actions =
                    actions.child(
                        Button::new("provider-check")
                            .small()
                            .disabled(busy)
                            .label("List models")
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.provider_action(id, None, w, cx)
                            })),
                    );
                if source.is_none_or(|(_, temporary)| temporary) {
                    actions = actions.child(
                        Button::new("provider-disconnect")
                            .small()
                            .disabled(busy)
                            .label(if page.key.is_some() {
                                "Remove session key"
                            } else {
                                "Disconnect"
                            })
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.provider_action(id, Some(Connection::Disconnect), w, cx)
                            })),
                    );
                }
            }
            view = view.child(actions);
            if let Some(Listing::Ready(models)) = self.lists.get(id) {
                view = view.child(rule()).child(label("Available models", TEXT));
                for model in models {
                    view = view.child(note(model.id.clone()))
                }
            }
            return view;
        }
        view = view.child(note(
            "Connect your accounts to make their models available in Syzygy.",
        ));
        for (i, id) in providers::names().enumerate() {
            let connected = page.connected.get(id) == Some(&true);
            let source = match id {
                "chatgpt" => "Browser sign-in",
                "codex" => "Codex CLI link",
                "claude-subscription" => "Claude Code grant",
                _ => "API key",
            };
            let status = if page.busy == Some(id) {
                "Connecting…"
            } else if connected {
                if providers::key_source(id).is_some() {
                    "Key configured"
                } else {
                    "Connected"
                }
            } else {
                "Not connected"
            };
            view = view.child(rule()).child(
                row()
                    .gap_3()
                    .flex_wrap()
                    .py_1()
                    .child(icon(IconName::Globe, 18.).text_color(rgb(0xaaa2ee)))
                    .child(
                        stack()
                            .flex_1()
                            .child(providers::label(id))
                            .child(note(source)),
                    )
                    .child(label(status, if connected { 0x8bdbbc } else { MUTED }))
                    .child(
                        Button::new(("provider", i))
                            .small()
                            .disabled(busy)
                            .label(if connected { "Manage" } else { "Connect" })
                            .on_click(
                                cx.listener(move |this, _, w, cx| this.select_provider(id, w, cx)),
                            ),
                    ),
            );
        }
        view
    }
}
