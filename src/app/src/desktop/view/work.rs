use super::*;

// The T02 sequence is rendered at twice its display size. Give the image a
// stable identity as the current tool count changes so it keeps its place.
static WORKING: LazyLock<Arc<Image>> = LazyLock::new(|| {
    Arc::new(Image::from_bytes(
        ImageFormat::Gif,
        include_bytes!("../../../assets/working.gif").to_vec(),
    ))
});

pub(super) fn working(pane: usize, turn: usize) -> Div {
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
        .child(label("Working", MUTED))
}

impl Desktop {
    pub(super) fn work_toggle(
        &self,
        id: usize,
        key: super::super::tabs::WorkKey,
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
        key: super::super::tabs::WorkKey,
        group: &super::super::transcript::WorkGroup<'_>,
        cx: &mut Context<Self>,
    ) -> Div {
        use super::super::transcript::Work;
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
                    let toggle = row()
                        .id(SharedString::from(format!(
                            "call-{}-{}-{n}",
                            key.chat, key.turn
                        )))
                        .debug_selector(|| format!("tool-toggle-{id}-{}-{n}", key.turn))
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
                        .child(
                            label(tool.caption.clone(), TEXT)
                                .text_size(px(13.))
                                .truncate()
                                .flex_1(),
                        )
                        .when(tool.result.is_none(), |el| el.child(label(state, MUTED)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let set = &mut this.tabs.get_mut(&id).unwrap().tool_details;
                            if !set.remove(&(key, n)) {
                                set.insert((key, n));
                            }
                            cx.notify();
                        }));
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
