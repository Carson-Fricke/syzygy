use super::super::{
    tabs::WorkKey,
    transcript::{Level, Notice, Work},
};
use super::*;

const WARN: u32 = 0xe9bc79;

// The T02 sequence is rendered at twice its display size. Give the image a
// stable identity as the current tool count changes so it keeps its place.
static WORKING: LazyLock<Arc<Image>> = LazyLock::new(|| {
    Arc::new(Image::from_bytes(
        ImageFormat::Gif,
        include_bytes!("../../../assets/working.gif").to_vec(),
    ))
});

pub(super) fn working(pane: usize, turn: usize, caption: &'static str) -> Div {
    row()
        .debug_selector(|| format!("working-{pane}-{turn}"))
        .h(px(20.))
        .gap(px(6.))
        .child(
            img(WORKING.clone())
                .id("working-orbs")
                .size(px(16.))
                .flex_none(),
        )
        .child(label(caption, MUTED))
}

/// The failure that holds a turn, after whatever the turn had written.
pub(super) fn fault(pane: usize, turn: usize, notice: &Notice, last: bool) -> Div {
    stack()
        .debug_selector(|| format!("fault-{pane}-{turn}"))
        .min_w_0()
        .gap_1()
        .child(
            row()
                .gap(px(6.))
                .child(icon(IconName::TriangleAlert, 14.).text_color(rgb(WARN)))
                .child(label(notice.title.clone(), WARN)),
        )
        .child(
            div()
                .id(("fault", turn))
                .max_h(px(90.))
                .overflow_y_scroll()
                .text_size(px(13.))
                .text_color(rgb(MUTED))
                .child(if last {
                    notice.guidance()
                } else {
                    notice.detail.clone()
                }),
        )
}

// Points from the work above into the message that cut it off.
static TURN: LazyLock<Arc<Image>> =
    LazyLock::new(|| glyph("M4 5h7a4 4 0 0 1 4 4v10M10 14l5 5 5-5", MUTED));

pub(super) fn interrupted(pane: usize, turn: usize) -> Div {
    row()
        .debug_selector(|| format!("interrupted-{pane}-{turn}"))
        .justify_end()
        .gap(px(3.))
        .pr(px(10.))
        .child(label("Interrupted", MUTED))
        .child(img(TURN.clone()).size(px(14.)).flex_none())
}

impl Desktop {
    pub(super) fn work_toggle(
        &self,
        id: usize,
        key: WorkKey,
        caption: String,
        cx: &mut Context<Self>,
    ) -> Div {
        let expanded = self.tabs[&id].disclosed.contains(&key);
        let toggle = Button::new(SharedString::from(format!(
            "disclosure-{}-{}-{:?}",
            key.chat, key.turn, key.group
        )))
        .xsmall()
        .ghost()
        .child(label(caption, MUTED))
        .child(
            icon(
                if expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                },
                14.,
            )
            .text_color(rgb(MUTED)),
        )
        .tooltip(if expanded { "Hide work" } else { "Show work" })
        .on_click(cx.listener(move |this, _, _, cx| {
            let set = &mut this.tabs.get_mut(&id).unwrap().disclosed;
            if !set.remove(&key) {
                set.insert(key);
            }
            cx.notify();
        }));
        row().child(
            div()
                .debug_selector(|| match key.group {
                    Some(start) => format!("group-toggle-{id}-{}-{start}", key.turn),
                    None => format!("work-toggle-{id}-{}", key.turn),
                })
                .child(toggle),
        )
    }

    pub(super) fn work_details(
        &self,
        id: usize,
        key: WorkKey,
        group: &super::super::transcript::WorkGroup<'_>,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut details = stack()
            .min_w_0()
            .gap_1()
            .ml_1()
            .pl_3()
            .border_l_1()
            .border_color(rgb(LINE));
        let mono = cx.theme().mono_font_family.clone();
        let code = |value: &str| {
            div()
                .font_family(mono.clone())
                .text_size(px(13.))
                .text_color(rgb(0xc5c5c5))
                .child(value.to_owned())
        };
        for (offset, entry) in group.details.iter().enumerate() {
            let n = group.detail_start() + offset;
            details = match entry {
                Work::Message(..) | Work::Spawn(_) => {
                    unreachable!("inline entries separate activity groups")
                }
                Work::Background(summary) => details.child(
                    label(summary.clone(), MUTED)
                        .debug_selector(|| format!("background-{id}-{}-{n}", key.turn))
                        .h(px(20.))
                        .line_height(px(20.))
                        .truncate(),
                ),
                Work::Reasoning(text) => details.child(
                    div()
                        .py_1()
                        .text_size(px(13.))
                        .text_color(rgb(MUTED))
                        .child(text.clone()),
                ),
                Work::Notice(notice) => {
                    let color = match notice.level {
                        Level::Activity => MUTED,
                        _ => WARN,
                    };
                    let caption = label(notice.title.clone(), color);
                    if notice.detail.is_empty() {
                        details.child(
                            caption
                                .debug_selector(|| format!("notice-{id}-{}-{n}", key.turn))
                                .h(px(20.))
                                .line_height(px(20.))
                                .truncate(),
                        )
                    } else {
                        let open = self.tabs[&id].tool_details.contains(&(key, n));
                        details
                            .child(
                                detail_row(id, key, n, open, caption, cx)
                                    .debug_selector(|| format!("notice-{id}-{}-{n}", key.turn)),
                            )
                            .when(open, |el| {
                                el.child(
                                    div()
                                        .debug_selector(|| {
                                            format!("notice-details-{id}-{}-{n}", key.turn)
                                        })
                                        .ml_3()
                                        .p_2()
                                        .rounded_md()
                                        .bg(rgb(PANEL))
                                        .text_size(px(13.))
                                        .text_color(rgb(MUTED))
                                        .child(notice.detail.clone()),
                                )
                            })
                    }
                }
                Work::Tool(tool) => {
                    let open = self.tabs[&id].tool_details.contains(&(key, n));
                    let state = if tool.result.is_some() {
                        "Result"
                    } else if self.chats[key.chat].transcript.turns[key.turn]
                        .summary
                        .is_some()
                    {
                        "No result"
                    } else if tool.started {
                        "Running"
                    } else {
                        "Requested"
                    };
                    let caption = label(tool.caption.clone(), TEXT).text_size(px(13.));
                    let toggle = detail_row(id, key, n, open, caption, cx)
                        .debug_selector(|| format!("tool-toggle-{id}-{}-{n}", key.turn))
                        .when(tool.result.is_none(), |el| el.child(label(state, MUTED)));
                    details.child(toggle).when(open, |el| {
                        el.child(
                            stack()
                                .debug_selector(|| format!("tool-details-{id}-{}-{n}", key.turn))
                                .ml_3()
                                .p_2()
                                .gap_1()
                                .rounded_md()
                                .bg(rgb(PANEL))
                                .child(label(format!("Arguments · {}", tool.id), MUTED))
                                .child(code(&tool.arguments))
                                .child(label(state, MUTED))
                                .when_some(tool.result.as_deref(), |el, text| el.child(code(text))),
                        )
                    })
                }
            };
        }
        if !group.thinking.is_empty() {
            details = details.child(
                div()
                    .text_size(px(13.))
                    .text_color(rgb(MUTED))
                    .child(group.thinking.to_owned()),
            );
        }
        details
    }
}

/// One entry of a work group whose details open below it.
fn detail_row(
    pane: usize,
    key: WorkKey,
    n: usize,
    open: bool,
    caption: Div,
    cx: &mut Context<Desktop>,
) -> motion::HoverDiv {
    row()
        .id(SharedString::from(format!(
            "call-{}-{}-{n}",
            key.chat, key.turn
        )))
        .gap_1()
        .min_w_0()
        .h(px(25.))
        .rounded_md()
        .cursor_pointer()
        .hover_fill(HOVER)
        .child(
            icon(
                if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                },
                13.,
            )
            .text_color(rgb(MUTED))
            .flex_none(),
        )
        .child(caption.truncate().flex_1())
        .on_click(cx.listener(move |this, _, _, cx| {
            let set = &mut this.tabs.get_mut(&pane).unwrap().tool_details;
            if !set.remove(&(key, n)) {
                set.insert((key, n));
            }
            cx.notify();
        }))
}
