//! Read-only account inspection from the existing context wheel. Network
//! reads are explicit, account-scoped and independent from model execution.
use super::*;
use crate::{
    chats::usage::{Group, Participant, group},
    desktop::{
        Chat,
        context_usage::{count_text, meter_bar},
    },
};
use runtime::{
    contracts::model::AccountMetric, engine::read::AccountTotals, responses::AccountStore,
};
use std::{
    collections::HashMap,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const ACCENT: u32 = 0xbba6ff;
const AMBER: u32 = 0xf0b678;
const FRESH: Duration = Duration::from_secs(120);

pub(super) struct Inspector {
    pub(super) providers: bool,
    selected: Option<Account>,
    draft: Option<ProviderBinding>,
}
impl Inspector {
    pub(super) fn new(chat: Option<&Chat>, accounts: &AccountStore) -> Self {
        let draft = chat.filter(|c| c.options.is_some()).and_then(|chat| {
            let provider = chat.provider();
            let account = providers::account(&provider, accounts).ok()?;
            Some(ProviderBinding {
                provider,
                account: account.fingerprint,
                model_id: chat.shown().model().clone(),
            })
        });
        Self {
            providers: true,
            selected: None,
            draft,
        }
    }

    fn selected<'a>(&self, groups: &'a [Group]) -> Option<&'a Group> {
        groups
            .iter()
            .find(|g| self.selected.as_ref() == Some(&g.binding.account()))
            .or_else(|| groups.first())
    }
}

pub(in crate::desktop) enum Report {
    Loading,
    Ready(Instant, Vec<AccountMetric>),
    Failed(Instant),
}
pub(in crate::desktop) type Reports = HashMap<Account, Report>;

/// Use the sidebar's parentage, including nested workflows but never forks.
fn descendants(chats: &[Chat], root: usize) -> Vec<usize> {
    let mut stack = vec![root];
    let mut result = vec![];
    while let Some(i) = stack.pop() {
        let chat = &chats[i];
        if chat.removed || (i != root && chat.fork_at.is_some()) {
            continue;
        }
        if chat.workflow.is_none() {
            result.push(i);
        }
        stack.extend(chat.children.iter().rev().copied());
    }
    result
}

impl Desktop {
    pub(in crate::desktop) fn inspecting_agent(&self, mut i: usize) -> bool {
        if !self.chats[i].agent
            || !self
                .panel
                .as_ref()
                .is_some_and(|p| p.page == Page::Usage && p.usage.providers)
        {
            return false;
        }
        let root = self.pane_index(self.focused);
        while i != root {
            let c = &self.chats[i];
            if c.fork_at.is_some() || c.removed {
                return false;
            }
            let Some(parent) = c.parent else { return false };
            i = parent;
        }
        true
    }

    pub(super) fn usage_groups(&self, panel: &Panel) -> Vec<Group> {
        let root = self.pane_index(self.focused);
        let ids = descendants(&self.chats, root);
        let participants = ids
            .iter()
            .map(|&i| {
                let c = &self.chats[i];
                let primary = i == root;
                let active = primary || c.busy || c.agent_status.is_some_and(|s| !s.terminal());
                Participant {
                    usage: &c.transcript.usage.requests,
                    fallback: if primary {
                        panel.usage.draft.as_ref()
                    } else {
                        None
                    },
                    active,
                    role: if primary {
                        if c.agent { "Agent" } else { "Primary" }
                    } else {
                        &c.title
                    },
                }
            })
            .collect::<Vec<_>>();
        group(&participants)
    }

    pub(super) fn inspect_providers(&mut self, cx: &mut Context<Self>) {
        let root = self.pane_index(self.focused);
        for index in descendants(&self.chats, root) {
            if index != root {
                self.request_refresh(index, false, cx);
            }
        }
        if let Some(panel) = &self.panel
            && let Some(group) = panel.usage.selected(&self.usage_groups(panel))
        {
            self.read_account_report(group.binding.account(), false, cx);
        }
    }

    pub(in crate::desktop) fn read_account_report(
        &mut self,
        account: Account,
        explicit: bool,
        cx: &mut Context<Self>,
    ) {
        let reports = &mut self.account_reports;
        match reports.get(&account) {
            Some(Report::Loading) => return,
            Some(Report::Ready(at, _) | Report::Failed(at))
                if at.elapsed() < FRESH && !explicit =>
            {
                return;
            }
            _ => {}
        }
        reports.insert(account.clone(), Report::Loading);
        let accounts = self.home.accounts.clone();
        let task = cx.background_executor().spawn(async move {
            let report = providers::account_usage(&account, &accounts);
            (account, report.ok())
        });
        cx.spawn(async move |this, cx| {
            let (account, metrics) = task.await;
            let _ = this.update(cx, |this, cx| {
                let now = Instant::now();
                this.account_reports.insert(
                    account,
                    match metrics {
                        Some(rows) => Report::Ready(now, rows),
                        None => Report::Failed(now),
                    },
                );
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn usage_tabs(&self, panel: &Panel, count: usize, cx: &mut Context<Self>) -> Div {
        let mut tabs = row()
            .flex_1()
            .min_w_0()
            .gap_1()
            .p_1()
            .rounded_lg()
            .bg(rgb(0x1c1c1e));
        let percent = self.usage_meter(self.focused).share();
        for (providers, id, title) in [
            (false, "usage-context", format!("Context · {percent}")),
            (true, "usage-providers", format!("Providers · {count}")),
        ] {
            let current = panel.usage.providers == providers;
            tabs = tabs.child(
                row()
                    .id(id)
                    .debug_selector(move || id.into())
                    .flex_1()
                    .min_w_0()
                    .h(px(29.))
                    .justify_center()
                    .rounded_md()
                    .cursor_pointer()
                    .when(current, |el| el.bg(rgb(0x414145)))
                    .when(!current, |el| el.hover(|el| el.bg(rgb(HOVER))))
                    .child(
                        label(title, if current { TEXT } else { MUTED })
                            .truncate()
                            .text_size(px(13.)),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(panel) = &mut this.panel {
                            panel.usage.providers = providers;
                            if providers {
                                this.inspect_providers(cx);
                            }
                            cx.notify();
                        }
                    })),
            );
        }
        tabs
    }

    pub(super) fn providers_page(
        &self,
        panel: &Panel,
        groups: &[Group],
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(current) = panel.usage.selected(groups) else {
            return stack()
                .py_2()
                .child(label("No active account details available.", MUTED));
        };
        let mut picks = row().flex_wrap().gap_1();
        for (i, g) in groups.iter().enumerate() {
            let b = g.binding.clone();
            let selected = current.binding == b;
            let role = match g.roles.as_slice() {
                [name] => name.clone(),
                roles => format!("{} + {}", roles[0], roles.len() - 1),
            };
            let name = providers::label(&b.provider).to_owned();
            picks = picks.child(
                stack()
                    .id(("usage-account", i))
                    .debug_selector(move || format!("usage-account-{i}"))
                    .flex_1()
                    .min_w(px(118.))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .cursor_pointer()
                    .hover_edge(if selected { ACCENT } else { LINE }, ACCENT)
                    .when(selected, |el| el.bg(rgb(0x393148)))
                    .child(
                        label(name, TEXT)
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(label(role, MUTED).truncate())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(panel) = &mut this.panel {
                            panel.usage.selected = Some(b.account());
                            this.read_account_report(b.account(), false, cx);
                            cx.notify();
                        }
                    })),
            );
        }
        stack()
            .gap_2()
            .pb_3()
            .debug_selector(|| "provider-usage".into())
            .child(picks)
            .child(self.account_usage_view(current.binding.account(), cx))
            .child(chat_totals(&current.totals))
            .child(label(current.models.join(" · "), MUTED).truncate())
    }

    pub(in crate::desktop) fn account_usage_view(
        &self,
        account: Account,
        cx: &mut Context<Self>,
    ) -> Div {
        let report = self.account_reports.get(&account);
        if report.is_none() {
            // The binding may have resolved after the operator opened the wheel.
            let pending = account.clone();
            let view = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = view.update(cx, |this, cx| this.read_account_report(pending, false, cx));
            });
        }
        let refresh = Button::new("refresh-usage")
            .small()
            .ghost()
            .icon(IconName::Redo)
            .tooltip("Refresh account usage")
            .on_click(cx.listener(move |this, _, _, cx| {
                this.read_account_report(account.clone(), true, cx);
                cx.notify();
            }));
        let mut page = stack().gap_2().child(
            row()
                .gap_1()
                .child(label("Account usage", TEXT).text_size(px(13.)).flex_1())
                .child(label(freshness(report), MUTED))
                .child(refresh),
        );
        match report {
            Some(Report::Ready(_, rows)) if !rows.is_empty() => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let mut metrics = row().flex_wrap().gap_3();
                for metric in rows {
                    metrics = metrics.child(
                        div()
                            .flex_1()
                            .min_w(px(228.))
                            .child(metric_row(metric, now)),
                    );
                }
                page = page.child(metrics);
            }
            None | Some(Report::Loading) => {}
            Some(Report::Ready(..)) => {
                page = page.child(label("This connection reports no account limits.", MUTED))
            }
            _ => {
                page = page.child(label(
                    "Account usage unavailable. Check the connection or refresh.",
                    MUTED,
                ))
            }
        }
        page
    }
}
fn freshness(report: Option<&Report>) -> String {
    match report {
        None | Some(Report::Loading) => "Checking…".into(),
        Some(Report::Ready(t, _)) => match t.elapsed().as_secs() {
            0..60 => "Just now".into(),
            n => format!("{}m ago", n / 60),
        },
        _ => String::new(),
    }
}

fn countdown(seconds: u64) -> String {
    match seconds {
        0 => "Reset due".into(),
        1..60 => "Resets in <1m".into(),
        60..3600 => format!("Resets in {}m", seconds / 60),
        3600..86400 => format!("Resets in {}h {}m", seconds / 3600, seconds / 60 % 60),
        _ => format!("Resets in {}d {}h", seconds / 86400, seconds / 3600 % 24),
    }
}
fn metric_row(metric: &AccountMetric, now: u64) -> Div {
    match metric {
        AccountMetric::Amount {
            label: name,
            value,
            unit,
        } => {
            let value = if unit == "USD" {
                format!("${value:.2}")
            } else {
                format!("{value:.2} {unit}")
            };
            pair(name, value, false)
        }
        AccountMetric::Window {
            label: name,
            used_percent,
            resets_at,
        } => {
            let left = (100. - used_percent).clamp(0., 100.);
            let color = if left <= 20. { AMBER } else { ACCENT };
            let reset = resets_at
                .map(|at| countdown(at.saturating_sub(now)))
                .unwrap_or_default();
            let remaining = if left > 0. && left < 1. {
                "<1% left".into()
            } else {
                format!("{left:.0}% left")
            };
            stack()
                .gap_1()
                .child(
                    row()
                        .gap_2()
                        .flex_wrap()
                        .child(label(name.clone(), TEXT))
                        .child(label(remaining, color))
                        .child(label(reset, MUTED).flex_1().text_right()),
                )
                .child(meter_bar(left as f32 / 100., color))
        }
    }
}
fn pair(name: &str, value: String, detail: bool) -> Div {
    row()
        .gap_2()
        .when(detail, |el| el.pl_3())
        .child(label(name.to_owned(), if detail { MUTED } else { TEXT }).flex_1())
        .child(label(value, if detail { MUTED } else { TEXT }))
}

fn chat_totals(t: &AccountTotals) -> Div {
    let mut rows = stack()
        .pt_2()
        .mt_1()
        .gap_1()
        .border_t_1()
        .border_color(rgb(LINE))
        .child(
            row()
                .justify_between()
                .child(
                    label("This chat", TEXT)
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(label(
                    format!(
                        "{} request{}",
                        t.requests,
                        if t.requests == 1 { "" } else { "s" }
                    ),
                    MUTED,
                )),
        );
    if t.requests == 0 {
        return rows.child(label("No completed requests yet.", MUTED));
    }
    let mut partial = false;
    for (name, count, detail, money) in [
        ("Input tokens", t.input, false, false),
        ("Cached input", t.cached, true, false),
        ("Cache writes", t.cache_written, true, false),
        ("Output tokens", t.output, false, false),
        ("Reasoning", t.reasoning, true, false),
        ("Total tokens", t.total, false, false),
        ("API spend", t.cost_usd_nanos, false, true),
    ] {
        if count.reports == 0 && (detail || money) {
            continue;
        }
        let text = count_text(count, t.requests, money);
        partial |= count.reports > 0 && count.reports < t.requests;
        rows = rows.child(pair(name, text, detail));
    }
    rows.when(partial, |el| {
        el.child(label("* Only some requests reported this value.", MUTED))
    })
}
