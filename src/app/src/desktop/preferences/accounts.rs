use super::*;
use crate::desktop::context_usage::count_text;
use crate::{chats::usage::Activity, settings::number};
use providers::Connection;
use runtime::{
    contracts::model::{Account, ServedModel},
    engine::read::{AccountTotals, ReportedCount},
};

pub(super) struct Details {
    account: Account,
    managing: bool,
    activity: Option<Result<Activity, ()>>,
    // Dropping the selection cancels its update, including on reconnect.
    _load: Task<()>,
}

impl Desktop {
    pub(super) fn load_provider(
        &mut self,
        id: &'static str,
        refresh: bool,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let account = self.home.account(id).ok();
        let page = &mut self.settings_page;
        page.connected.insert(id, account.is_some());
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
        page.details = None;
        cx.notify();
        let Some(account) = account else { return };
        // Account limits, local history and model discovery are independent.
        // A slow or unsupported provider endpoint must not hide the others.
        let store = self.store.clone();
        let selected = account.clone();
        let read = cx
            .background_executor()
            .spawn(async move { store.account_activity(&selected).map_err(|_| ()) });
        let load = cx.spawn(async move |this, cx| {
            let activity = read.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(details) = &mut this.settings_page.details {
                    details.activity = Some(activity);
                    cx.notify();
                }
            });
        });
        self.settings_page.details = Some(Details {
            account: account.clone(),
            managing: false,
            activity: None,
            _load: load,
        });
        self.read_account_report(account, refresh, cx);
        self.lists.remove(id);
        self.list_provider_models(id, w, cx);
    }

    fn provider_action(
        &mut self,
        id: &'static str,
        action: Connection,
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
        let (prompts, receiver) = async_channel::unbounded::<providers::Prompt>();
        cx.spawn_in(w, async move |this, cx| {
            while let Ok(prompt) = receiver.recv().await {
                let _ = this.update(cx, |this, cx| {
                    match prompt {
                        providers::Prompt::OpenUrl(url) => cx.open_url(&url),
                        providers::Prompt::Notice(text) => {
                            this.settings_page.message = Some(text);
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
        let task = cx.background_executor().spawn(async move {
            providers::change_connection(id, &accounts, action, |prompt| {
                prompts
                    .send_blocking(prompt)
                    .map_err(|_| std::io::Error::other("Settings closed"))
            })
            .map_err(|e| e.to_string())
        });
        cx.spawn_in(w, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, w, cx| {
                let page = &mut this.settings_page;
                page.busy = None;
                let connected = this.home.account(id).is_ok();
                page.connected.insert(id, connected);
                if let Err(error) = result {
                    if page.section == Section::Providers && page.provider.is_none_or(|p| p == id) {
                        page.error = Some(error);
                    }
                } else {
                    this.lists.remove(id);
                    if page.provider == Some(id) {
                        this.load_provider(id, true, w, cx);
                    } else if connected {
                        this.list_provider_models(id, w, cx);
                    }
                    this.chats[this.active].prepare(&this.home);
                }
                cx.notify()
            });
        })
        .detach();
        cx.notify();
    }

    fn connection_controls(&self, id: &'static str, cx: &mut Context<Self>) -> Div {
        let page = &self.settings_page;
        let busy = page.busy.is_some();
        let connected = page.details.is_some();
        let mut view = stack().gap_2().p_3().rounded_lg().bg(rgb(PANEL));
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
            "github-copilot" => (
                "Sign in with GitHub",
                "Open the GitHub device page and enter the code shown below.",
            ),
            _ => (
                "Use session key",
                "The key is kept in memory until you remove it or quit Syzygy.",
            ),
        };

        view = view.child(note(description));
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
                    this.provider_action(id, Connection::Connect(key), w, cx)
                })),
        );
        if connected && source.is_none_or(|(_, temporary)| temporary) {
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
                        this.provider_action(id, Connection::Disconnect, w, cx)
                    })),
            );
        }

        view.child(actions)
    }

    pub(super) fn provider_settings(&self, cx: &mut Context<Self>) -> Div {
        let page = &self.settings_page;
        let mut view = stack().gap_3().p_5();
        if let Some(id) = page.provider {
            let mut header = row()
                .gap_2()
                .flex_wrap()
                .child(
                    Button::new("providers-all")
                        .ghost()
                        .small()
                        .icon(IconName::ArrowLeft)
                        .tooltip("All providers")
                        .on_click(cx.listener(|this, _, w, cx| this.settings_back(w, cx))),
                )
                .child(heading(providers::label(id)).flex_1().min_w(px(148.)));
            if let Ok(contract) = providers::wire_contract(id) {
                header = header.child(note(contract.to_string()));
            }
            let Some(details) = &page.details else {
                return view.child(header).child(self.connection_controls(id, cx));
            };
            header = header.child(label("Connected", 0x8bdbbc)).child(
                Button::new("manage-connection")
                    .small()
                    .label(if details.managing {
                        "Done"
                    } else {
                        "Manage connection"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(details) = &mut this.settings_page.details {
                            details.managing = !details.managing;
                            cx.notify();
                        }
                    })),
            );
            view = view.child(header);
            if details.managing {
                view = view.child(self.connection_controls(id, cx));
            }
            return view
                .child(rule())
                .child(self.account_usage_view(details.account.clone(), cx))
                .child(rule())
                .child(activity_summary(details))
                .child(rule())
                .child(model_list(self.lists.get(id), details));
        }
        view = view.child(note(
            "Choose a provider to view account usage, models and connection settings.",
        ));
        for (i, id) in providers::names().enumerate() {
            let connected = page.connected.get(id) == Some(&true);
            let source = match id {
                "chatgpt" => "Browser sign-in",
                "codex" => "Codex CLI link",
                "claude-subscription" => "Claude Code grant",
                "github-copilot" => "GitHub device grant",
                _ => "API key",
            };
            let status = if page.busy == Some(id) {
                "Working…"
            } else if connected {
                if providers::key_source(id).is_some() {
                    "Key configured"
                } else {
                    "Connected"
                }
            } else {
                "Connect"
            };
            view = view.child(rule()).child(
                row()
                    .id(("provider", i))
                    .debug_selector(move || format!("provider-{id}"))
                    .gap_3()
                    .flex_wrap()
                    .p_2()
                    .rounded_lg()
                    .cursor_pointer()
                    .hover(|el| el.bg(rgb(HOVER)))
                    .on_click(
                        cx.listener(move |this, _, w, cx| this.load_provider(id, false, w, cx)),
                    )
                    .child(icon(IconName::Globe, 18.).text_color(rgb(0xaaa2ee)))
                    .child(
                        stack()
                            .flex_1()
                            .child(providers::label(id))
                            .child(note(source)),
                    )
                    .child(label(status, if connected { 0x8bdbbc } else { MUTED }))
                    .child(icon(IconName::ChevronRight, 14.).text_color(rgb(MUTED))),
            );
        }
        view
    }
}

fn activity_summary(details: &Details) -> Div {
    let view = stack()
        .gap_3()
        .debug_selector(|| "settings-activity".into())
        .child(
            row()
                .flex_wrap()
                .gap_2()
                .child(label("Syzygy activity", TEXT).text_size(px(14.)).flex_1())
                .child(label("All workspaces · All time", MUTED)),
        );
    let activity = match &details.activity {
        None => return view.child(note("Reading saved requests…")),
        Some(Err(())) => {
            return view.child(note("Couldn’t read local activity. Refresh to try again."));
        }
        Some(Ok(activity)) => activity,
    };
    let t = &activity.total;
    if t.requests == 0 {
        return view.child(note("No completed requests for this account yet."));
    }
    let mut metrics = row().gap_3().flex_wrap();
    let mut partial = false;
    for (name, count, money) in [
        (
            "Requests",
            ReportedCount {
                value: t.requests,
                reports: t.requests,
            },
            false,
        ),
        ("Input tokens", t.input, false),
        ("Cached input", t.cached, false),
        ("Output tokens", t.output, false),
        ("API spend", t.cost_usd_nanos, true),
    ] {
        let value = count_text(count, t.requests, money);
        partial |= count.reports > 0 && count.reports < t.requests;
        metrics = metrics.child(
            stack()
                .flex_1()
                .min_w(px(104.))
                .gap_1()
                .child(label(name, MUTED))
                .child(
                    label(value, TEXT)
                        .text_size(px(17.))
                        .font_weight(FontWeight::SEMIBOLD),
                ),
        );
    }
    view.child(metrics)
        .when(t.cached.reports > 0, |view| {
            view.child(label("Input tokens include cached input.", MUTED))
        })
        .when(partial, |view| {
            view.child(label("* Only some requests reported this value.", MUTED))
        })
}

fn model_row(id: &str, model: Option<&ServedModel>, totals: Option<&AccountTotals>) -> Div {
    let title = model
        .map(|model| model.name.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(id);
    let mut identity = stack()
        .min_w(px(148.))
        .flex_1()
        .gap_1()
        .child(label(title.to_owned(), TEXT).text_size(px(14.)).truncate());
    if title != id {
        identity = identity.child(label(id.to_owned(), MUTED).truncate())
    }
    let mut line = row()
        .flex_wrap()
        .gap_3()
        .py_2()
        .border_t_1()
        .border_color(rgb(LINE))
        .child(identity);
    if let Some(t) = totals {
        let requests = if t.requests == 1 {
            "1 request".to_string()
        } else {
            format!("{} requests", number(t.requests as usize))
        };
        line = line.child(
            stack()
                .items_end()
                .child(label(requests, 0xbeb4fe))
                .child(label(
                    format!(
                        "{} in · {} out",
                        count_text(t.input, t.requests, false),
                        count_text(t.output, t.requests, false)
                    ),
                    MUTED,
                )),
        );
    }
    if let Some(model) = model
        && model.context_window > 0
    {
        line = line.child(
            label(
                format!("{} context", number(model.context_window as usize)),
                MUTED,
            )
            .min_w(px(110.))
            .text_right(),
        );
    }
    line
}

fn model_list(list: Option<&Listing>, details: &Details) -> Div {
    let models = match list {
        Some(Listing::Ready(models)) => models.as_slice(),
        _ => &[],
    };
    let usage = details
        .activity
        .as_ref()
        .and_then(|res| res.as_ref().ok())
        .map(|a| &a.models);
    let mut view = stack()
        .gap_2()
        .debug_selector(|| "settings-models".into())
        .child(
            label(
                if models.is_empty() {
                    "Available models".into()
                } else {
                    format!("Available models · {}", models.len())
                },
                TEXT,
            )
            .text_size(px(14.)),
        );
    view = match list {
        Some(Listing::Failed(error)) => view.child(note(format!("Couldn’t load models. {error}"))),
        Some(Listing::Ready(models)) if models.is_empty() => {
            view.child(note("No models returned for this account."))
        }
        Some(Listing::Ready(_)) => view,
        _ => view.child(note("Loading models…")),
    };
    let mut ordered = models
        .iter()
        .map(|model| (model, usage.and_then(|rows| rows.get(&model.id))))
        .collect::<Vec<_>>();
    ordered.sort_by_key(|(_, activity)| std::cmp::Reverse(activity.map_or(0, |t| t.requests)));
    for (model, totals) in ordered {
        view = view.child(
            model_row(&model.id, Some(model), totals)
                .debug_selector(|| format!("settings-model-{}", model.id)),
        );
    }
    if let Some(rows) = usage {
        let mut other = rows
            .iter()
            .filter(|(id, _)| !models.iter().any(|m| &m.id == *id))
            .peekable();
        if other.peek().is_some() {
            view = view.child(label("Other recorded models", MUTED).mt_2());
            for (id, totals) in other {
                view = view.child(model_row(id, None, Some(totals)));
            }
        }
    }
    view
}
