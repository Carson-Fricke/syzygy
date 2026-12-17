//! Estimate the next input, using the most recent measured input as a baseline.
use super::{
    Desktop,
    view::{HOVER, LINE, MUTED, TEXT, label, row, stack},
};
use gpui::{prelude::*, *};
use gpui_component::{
    plot::shape::{Arc, ArcData},
    tooltip::Tooltip,
};
use runtime::engine::{
    StoredMessage,
    read::{RequestEnd, RequestStart},
};
use std::sync::LazyLock;
use syzygy_agent::Harness;

#[cfg(test)]
#[path = "../../tests/unit/context_usage.rs"]
mod tests;

pub(super) fn tokens(text: &str) -> usize {
    tiktoken_rs::o200k_base_singleton().count_ordinary(text)
}

// Each harness's instructions and tools, shared by its chats. Avoid
// tokenizing the schemas on every keystroke or when restoring a workspace
// with many conversations.
static BASE: LazyLock<[[usize; 2]; 2]> = LazyLock::new(|| {
    [Harness::ClaudeCode, Harness::Codex].map(|harness| {
        let tools =
            serde_json::to_string(&harness.advertised()).expect("serializable tool schemas");
        [tokens(harness.instructions()), tokens(&tools)]
    })
});

#[derive(Default)]
pub(super) struct Usage {
    /// The chat's model works in Codex's harness, not Claude Code's.
    codex: bool,
    messages: usize,
    calls: usize,
    results: usize,
    pending: Option<(String, [usize; 5])>,
    measured: Option<([usize; 5], usize)>,
}

impl Usage {
    pub fn message(&mut self, message: &StoredMessage) {
        let content = message.message.content();
        if content.correlation().is_some() {
            self.results += tokens(&crate::chats::tool_output(content));
        } else {
            self.messages += tokens(content.text());
            for request in content.requests() {
                self.calls += tokens(request.name()) + tokens(request.arguments());
            }
        }
    }

    /// Count the instructions and tools of the harness `model` works in.
    pub fn model(&mut self, model: Option<&str>) {
        self.codex = model.is_some_and(|model| Harness::for_model("", model) == Harness::Codex);
    }

    fn counts(&self) -> [usize; 5] {
        let base = BASE[usize::from(self.codex)];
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

fn number(n: usize) -> String {
    let digits = n.to_string();
    let mut result = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i != 0 && (digits.len() - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(digit);
    }
    result
}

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

impl Desktop {
    pub(super) fn context_meter(&self) -> impl IntoElement + use<> {
        let chat = &self.chats[self.active];
        let usage = &chat.transcript.usage;
        let counts = usage.breakdown(self.draft_tokens);
        let measured = usage.measured.map(|(_, n)| n);
        let used = counts.iter().sum::<usize>();
        let model = chat.model.clone().unwrap_or_default();
        let limit =
            tiktoken_rs::model::get_context_size(model.strip_prefix("openai/").unwrap_or(&model))
                .filter(|n| *n > 0);
        let color = match limit {
            Some(n) if used >= n => 0xf0aaa2,
            Some(n) if used >= n * 4 / 5 => 0xe9bc79,
            _ => 0x80c3b2,
        };
        row()
            .id(("context", self.active))
            .size(px(28.))
            .justify_center()
            .rounded_md()
            .hover(|el| el.bg(rgb(HOVER)))
            .child(usage_ring(used, limit, color))
            .hoverable_tooltip(move |window, cx| {
                let model = model.clone();
                Tooltip::element(move |_, _| {
                    let mut panel = stack()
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
                                .child(label(model.clone(), MUTED).max_w(px(165.)).truncate()),
                        );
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
                        panel = panel.child(
                            div()
                                .w_full()
                                .h(px(5.))
                                .rounded_full()
                                .overflow_hidden()
                                .bg(rgb(LINE))
                                .child(
                                    div()
                                        .h_full()
                                        .min_w(px(if used > 0 { 2. } else { 0. }))
                                        .w(relative((used as f32 / limit as f32).min(1.)))
                                        .bg(rgb(color)),
                                ),
                        );
                    }
                    panel = panel.child(label("Estimated breakdown", MUTED).mt_1());
                    let mut bar = row().w_full().h(px(7.)).rounded_full().overflow_hidden();
                    let mut rows = stack().gap_1();
                    for (i, ((name, color), count)) in
                        CATEGORIES.into_iter().zip(counts).enumerate()
                    {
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
                })
                .p_3()
                .build(window, cx)
            })
    }
}
