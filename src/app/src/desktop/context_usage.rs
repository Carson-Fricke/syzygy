//! Estimate the next input, using the most recent measured input as a baseline.
use super::motion::HoverExt;
use super::{
    Desktop, options,
    view::{HOVER, LINE, MUTED, TEXT, label, row, stack},
};
use crate::settings::number;
use gpui::{prelude::*, *};
use gpui_component::{
    plot::shape::{Arc, ArcData},
    tooltip::Tooltip,
};
use runtime::engine::configuration::Resolution;
use runtime::engine::{
    StoredMessage,
    read::{Event, Fact, ReportedCount, RequestEnd, RequestStart, RequestUsage},
};

#[cfg(test)]
#[path = "../../tests/unit/context_usage.rs"]
mod tests;

pub(super) fn tokens(text: &str) -> usize {
    tiktoken_rs::o200k_base_singleton().count_ordinary(text)
}

#[derive(Clone, Default)]
pub(super) struct Usage {
    pub requests: RequestUsage,
    window: Option<u32>,
    model: String,
    contract: Option<String>,
    base: [usize; 2],
    messages: usize,
    calls: usize,
    results: usize,
    pending: Option<(String, [usize; 5])>,
    measured: Option<([usize; 5], usize)>,
}

impl Usage {
    pub fn record(&mut self, event: &Event) {
        self.requests.apply(event);
        let fact = &event.fact;
        if let Some(resolution) = fact.resolution() {
            self.resolve(resolution);
        }
        if let Some(message) = fact.message() {
            self.message(message);
        }
        match fact {
            Fact::RequestStarted(start) => self.begin(start),
            Fact::RequestEnded(end) => self.finish(end),
            _ => {}
        }
    }

    pub fn message(&mut self, message: &StoredMessage) {
        let content = message.message.content();
        if content.correlation().is_some() {
            self.results += tokens(&crate::chats::display_result(message));
        } else {
            self.messages += tokens(content.text());
            for request in content.requests() {
                self.calls += tokens(request.name()) + tokens(request.arguments());
            }
        }
    }

    pub fn resolve(&mut self, snapshot: &Resolution) {
        self.window = snapshot
            .resolved
            .context_window
            .or(Some(snapshot.catalog.context_window))
            .filter(|n| *n > 0);
        let base = [
            // Estimate static overhead until the first measured input is available.
            snapshot.prompt_bytes.div_ceil(4),
            snapshot.declaration_bytes.div_ceil(4),
        ];
        let model = &snapshot.resolved.model;
        let contract = snapshot
            .provider_model
            .contract
            .as_ref()
            .map(ToString::to_string);
        // Other settings leave what was measured as it is.
        if base == self.base && *model == self.model && self.contract == contract {
            return;
        }
        self.contract = contract;
        self.base = base;
        self.model.clone_from(model);
        self.measured = None;
        self.pending = None;
    }
    fn counts(&self) -> [usize; 5] {
        let base = self.base;
        [base[0], base[1], self.messages, self.calls, self.results]
    }

    pub fn begin(&mut self, start: &RequestStart) {
        // A reply is logged before its request ends, but wasn't part of
        // that input. Summary and evidence requests read other input.
        self.pending = start
            .own()
            .then(|| (start.invocation.clone(), self.counts()));
    }

    pub fn finish(&mut self, end: &RequestEnd) {
        if let Some((id, before)) = &self.pending
            && end.invocation == *id
        {
            if let Some(input) = end.usage.and_then(|usage| usage.input_tokens) {
                self.measured = Some((*before, input as usize));
            }
            self.pending = None;
        }
    }

    pub fn breakdown(&self, draft: usize) -> [usize; 7] {
        let mut counts = self.counts();
        let mut other = 0;
        if let Some((before, input)) = self.measured {
            let estimate = before.iter().sum::<usize>();
            // Provider framing and native replay can add tokens. If our local
            // tokenizer overcounts, proportionally fit just the measured prefix.
            if estimate > input {
                let mut sum = 0;
                let mut assigned = 0;
                for (count, previous) in counts.iter_mut().zip(before) {
                    sum += previous;
                    let through = (sum as u128 * input as u128 / estimate as u128) as usize;
                    *count = *count - previous + (through - assigned);
                    assigned = through;
                }
            } else {
                other = input - estimate;
            }
        }
        let [system, tools, messages, calls, results] = counts;
        [system, tools, messages, calls, results, other, draft]
    }
}

const CATEGORIES: [(&str, u32); 7] = [
    ("System prompt", 0xb9a5eb),
    ("Tool descriptions", 0x8caee8),
    ("Messages", 0x80c3b2),
    ("Tool calls", 0xe9bc79),
    ("Tool results", 0xd99078),
    ("Other input", 0x969ca8),
    ("Unsent draft", 0xe7a3c5),
];

fn percent(used: usize, limit: usize) -> String {
    if limit == 0 {
        return "—".into();
    }
    let value = used as f64 * 100. / limit as f64;
    if value > 0. && value < 1. {
        "<1%".into()
    } else {
        format!("{value:.0}%")
    }
}

fn usage_ring(used: usize, limit: Option<usize>, color: u32) -> impl IntoElement {
    use std::f32::consts::TAU;

    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let ring = Arc::new().outer_radius(9.).inner_radius(6.5);
            let paint = |start, end, color, window: &mut Window| {
                let arc = ArcData {
                    data: &(),
                    index: 0,
                    value: end - start,
                    start_angle: start,
                    end_angle: end,
                    pad_angle: 0.,
                };
                ring.paint(&arc, rgb(color), None, None, &bounds, window);
            };
            if let Some(limit) = limit {
                paint(0., TAU, 0x606368, window);
                if used > 0 {
                    // Keep even a tiny nonzero input visible at icon size.
                    paint(
                        0.,
                        (TAU * used as f32 / limit as f32).clamp(0.24, TAU),
                        color,
                        window,
                    );
                }
            } else {
                // A dashed track distinguishes an unknown window from an empty one.
                for i in 0..8 {
                    let start = i as f32 * TAU / 8.;
                    paint(start, start + 0.53, MUTED, window);
                }
            }
        },
    )
    .size(px(20.))
}

#[derive(Clone)]
pub(super) struct Meter {
    model: String,
    contract: Option<String>,
    counts: [usize; 7],
    measured: Option<usize>,
    used: usize,
    limit: Option<usize>,
    color: u32,
}

pub(super) fn meter_bar(ratio: f32, color: u32) -> Div {
    div()
        .w_full()
        .h(px(5.))
        .rounded_full()
        .overflow_hidden()
        .bg(rgb(LINE))
        .child(
            div()
                .h_full()
                .rounded_full()
                .min_w(px(if ratio > 0. { 2. } else { 0. }))
                .w(relative(ratio.clamp(0., 1.)))
                .bg(rgb(color)),
        )
}

pub(super) fn count_text(count: ReportedCount, requests: u64, money: bool) -> String {
    if count.reports == 0 {
        return "—".into();
    }
    let mut value = if money {
        format!("${:.4}", count.value as f64 / 1e9)
    } else {
        number(count.value as usize)
    };
    if count.reports < requests {
        value.push('*');
    }
    value
}

impl Meter {
    pub(super) fn share(&self) -> String {
        self.limit
            .map(|n| percent(self.used, n))
            .unwrap_or_else(|| "—".into())
    }
    pub(super) fn details(&self) -> Div {
        let Self {
            counts,
            measured,
            used,
            limit,
            color,
            ..
        } = *self;
        let mut panel = stack().gap_2();
        let summary = match limit {
            Some(n) => format!(
                "{} of {} tokens · {} used",
                number(used),
                number(n),
                percent(used, n)
            ),
            None => format!("{} tokens · Window size unknown", number(used)),
        };
        panel = panel.child(label(summary, TEXT).text_size(px(13.)));
        if let Some(limit) = limit {
            panel = panel.child(meter_bar(used as f32 / limit as f32, color));
        }
        panel = panel.child(label("Estimated breakdown", MUTED).mt_1());
        let mut bar = row().w_full().h(px(7.)).rounded_full().overflow_hidden();
        let mut rows = stack().gap_1();
        for (i, ((name, color), count)) in CATEGORIES.into_iter().zip(counts).enumerate() {
            if count == 0 && i >= 5 {
                continue;
            }
            if count > 0 {
                bar = bar.child(
                    div()
                        .h_full()
                        .w(relative(count as f32 / used as f32))
                        .bg(rgb(color)),
                );
            }
            rows = rows.child(
                row()
                    .gap_2()
                    .child(div().size(px(8.)).rounded(px(2.)).bg(rgb(color)))
                    .child(label(name, TEXT).flex_1())
                    .child(label(number(count), TEXT))
                    .child(label(percent(count, used), MUTED).w(px(40.)).text_right()),
            );
        }
        let mut foot = stack().pt_2().border_t_1().border_color(rgb(LINE));
        if let Some(input) = measured {
            foot = foot.child(label(
                format!("Last request · {} input tokens reported", number(input)),
                MUTED,
            ));
        }
        panel
            .child(bar)
            .child(rows)
            .child(foot.child(label("Shares are of the estimated next input.", MUTED)))
    }
}

impl Desktop {
    pub(super) fn usage_meter(&self, id: usize) -> Meter {
        let tab = &self.tabs[&id];
        let chat = &self.chats[self.pane_index(id)];
        let usage = &chat.transcript.usage;
        let counts = usage.breakdown(tab.draft_tokens);
        let measured = usage.measured.map(|(_, n)| n);
        let used = counts.iter().sum::<usize>();
        let (config, served) = self.preview(id);
        let (model, limit) = if chat.agent {
            (usage.model.clone(), usage.window)
        } else {
            let size = config.values().map(|values| values.context);
            (
                config.model().clone(),
                options::window(served, size.unwrap_or_default()),
            )
        };
        let limit = limit.map(|n| n as usize);
        let color = match limit {
            Some(n) if used >= n => 0xf0aaa2,
            Some(n) if used >= n * 4 / 5 => 0xe9bc79,
            _ => 0x80c3b2,
        };
        Meter {
            contract: (model == usage.model)
                .then(|| usage.contract.clone())
                .flatten(),
            model,
            counts,
            measured,
            used,
            limit,
            color,
        }
    }

    pub(super) fn context_meter(
        &self,
        id: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let meter = self.usage_meter(id);
        row()
            .id(("context", id))
            .debug_selector(|| format!("context-meter-{id}"))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, w, cx| {
                this.focus_tab(id, cx);
                this.open_panel(true, w, cx)
            }))
            .size(px(28.))
            .justify_center()
            .rounded_md()
            .hover_fill(HOVER)
            .child(usage_ring(meter.used, meter.limit, meter.color))
            .hoverable_tooltip(move |window, cx| {
                let meter = meter.clone();
                Tooltip::element(move |_, _| {
                    stack()
                        .w(px(302.))
                        .gap_2()
                        .font_family(".SystemUIFont")
                        .child(
                            row()
                                .justify_between()
                                .child(
                                    label("Context usage", TEXT)
                                        .text_size(px(15.))
                                        .font_weight(FontWeight::SEMIBOLD),
                                )
                                .child(
                                    label(meter.model.clone(), MUTED).max_w(px(165.)).truncate(),
                                ),
                        )
                        .when_some(meter.contract.clone(), |el, contract| {
                            el.child(label(contract, MUTED))
                        })
                        .child(meter.details())
                        .child(label("Click for provider usage", MUTED))
                })
                .p_3()
                .build(window, cx)
            })
    }
}
