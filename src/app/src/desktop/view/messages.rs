//! User prompts and messages from other agents share per-pane disclosure.
use super::*;
use crate::desktop::turn_selector::reply_excerpt;
use gpui_component::tooltip::Tooltip;

const EDGE: u32 = 0x3b3b3f;
const FILL: u32 = 0x1f1f21;
const PROMPT_LINES: usize = 16;
const PROMPT_FONT: Pixels = px(15.);
const PROMPT_PADDING: Pixels = px(15.);

pub(super) struct UserPrompt<'a> {
    pub chat: usize,
    pub text: &'a str,
    pub assignment: bool,
    pub inherited: bool,
}

pub(super) struct Note<'a> {
    pub chat: usize,
    pub sender: &'a str,
    pub text: &'a str,
    pub marked: bool,
}

impl Desktop {
    fn toggle_message(
        pane: usize,
        key: (usize, usize),
    ) -> impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) {
        move |this, _, _, cx| {
            let start = this.chat_view(pane).turns.start;
            let tab = this.tabs.get_mut(&pane).unwrap();
            if tab.messages.remove(&key) {
                // A collapse at the foot of a large message can leave the
                // scroll offset thousands of pixels beyond its new height.
                let top = tab.turns.logical_scroll_top();
                if top.item_ix + start == key.1 && top.offset_in_item > px(0.) {
                    tab.turns.scroll_to(ListOffset {
                        item_ix: top.item_ix,
                        ..Default::default()
                    });
                }
            } else {
                tab.messages.insert(key);
            }
            cx.notify();
        }
    }

    pub(super) fn user_message(
        &self,
        prompt: UserPrompt<'_>,
        message: Message<'_>,
        cap: Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let UserPrompt {
            chat,
            text,
            assignment,
            inherited,
        } = prompt;
        let (pane, turn) = (message.pane, message.turn);
        let tab = &self.tabs[&pane];
        let key = (chat, turn);
        let open = tab.messages.contains(&key);
        // Bound shaping work for large pastes. Never change the stored text
        // or its byte offsets, including while a submission is pending.
        let sample = &text[..text.floor_char_boundary(4096)];
        let end = sample
            .match_indices('\n')
            .nth(PROMPT_LINES)
            .map_or(sample.len(), |(i, _)| i);
        let shown = if open { text } else { &text[..end] };
        let (value, runs) = inline::literal(shown, message.selected(0, shown.len()), cx);
        let mut width = cap;
        let mut overflow = end < text.len();
        if !overflow {
            let inner = (cap - PROMPT_PADDING * 2.).max(px(1.));
            if let Ok(lines) = window.text_system().shape_text(
                value.clone(),
                PROMPT_FONT,
                &runs,
                Some(inner),
                None,
            ) {
                let rows: usize = lines.iter().map(|l| 1 + l.wrap_boundaries().len()).sum();
                overflow = rows > PROMPT_LINES;
                // Give flex the final bubble width before measuring its height.
                if !assignment && !inherited && text.len() < 256 {
                    let natural = lines.iter().map(|l| l.width()).max().unwrap_or_default();
                    width = cap.min(natural.ceil() + PROMPT_PADDING * 2. + px(2.));
                }
            }
        }
        let content = StyledText::new(value).with_runs(runs);
        let layout = content.layout().clone();
        let fill: Hsla = rgb(if tab.jumped_to == Some(turn) {
            0x393642
        } else {
            HOVER
        })
        .into();
        let line_height = PROMPT_FONT * 1.5;
        let mut bubble = stack()
            .debug_selector(|| format!("prompt-{pane}-{turn}"))
            .relative()
            .w(width)
            .flex_none()
            .min_w_0()
            .gap_1()
            .rounded(px(15.))
            .px(PROMPT_PADDING)
            .py(px(10.))
            .bg(fill)
            .text_size(PROMPT_FONT)
            .line_height(line_height)
            .when(assignment, |el| el.child(label("Assignment", MUTED)))
            .when(inherited, |el| el.child(label("Inherited", MUTED)))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .cursor_text()
                    .whitespace_normal()
                    .when(!open, |el| {
                        el.max_h(line_height * PROMPT_LINES).overflow_hidden()
                    })
                    .child(content),
            );
        if overflow {
            let toggle = row()
                .id(("toggle-prompt", turn))
                .debug_selector(|| format!("toggle-prompt-{pane}-{turn}"))
                .justify_center()
                .h(px(24.))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(Self::toggle_message(pane, key)))
                .tooltip(move |w, cx| {
                    Tooltip::new(if open {
                        "Collapse message"
                    } else {
                        "Expand message"
                    })
                    .build(w, cx)
                })
                .child(
                    icon(
                        if open {
                            IconName::ChevronUp
                        } else {
                            IconName::ChevronDown
                        },
                        16.,
                    )
                    .text_color(rgb(TEXT)),
                );
            bubble = bubble.child(if open {
                toggle.w_full()
            } else {
                toggle
                    .absolute()
                    .bottom(px(4.))
                    .left(PROMPT_PADDING)
                    .right(PROMPT_PADDING)
                    .h(px(54.))
                    .pt(px(30.))
                    .bg(linear_gradient(
                        180.,
                        linear_color_stop(fill.opacity(0.), 0.),
                        linear_color_stop(fill, 0.65),
                    ))
            });
        }
        message.listen_prompt(bubble, layout, cx)
    }

    /// Agents go by their own title. The chat they work for is the primary.
    fn sender_name(&self, sender: &str) -> String {
        match self.conversation_index(sender) {
            Some(i) if self.chats[i].agent => self.chats[i].title.clone(),
            Some(_) => "Primary".into(),
            None => "Agent".into(),
        }
    }

    pub(super) fn agent_message(
        &self,
        note: Note<'_>,
        message: Message<'_>,
        cap: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let Note { chat, sender, .. } = note;
        let (pane, turn) = (message.pane, message.turn);
        let key = (chat, turn);
        let open = self.tabs[&pane].messages.contains(&key);
        let name = self.sender_name(sender);
        let tip = format!("Message from {name}");
        let line = row()
            .id(SharedString::from(format!("message-{chat}-{turn}")))
            .debug_selector(|| format!("message-{pane}-{turn}"))
            .h(px(32.))
            .min_w_0()
            .gap_2()
            .px(px(11.))
            .rounded(px(15.))
            .cursor_pointer()
            .on_click(cx.listener(Self::toggle_message(pane, key)))
            .child(
                icon(IconName::Bot, 15.)
                    .text_color(rgb(ACTIVE_CHAT))
                    .flex_none(),
            )
            .child(
                label(name, TEXT)
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .max_w(cap * 0.5)
                    .flex_none()
                    .truncate(),
            );
        let chevron = |name| icon(name, 14.).text_color(rgb(MUTED)).flex_none();
        let fill = if note.marked { 0x393642 } else { FILL };
        let bubble = stack()
            .min_w_0()
            .border_1()
            .border_color(rgb(EDGE))
            .rounded(px(16.))
            .bg(rgb(fill));
        if !open {
            let line = line
                .child(
                    div()
                        .min_w_0()
                        .text_size(px(13.))
                        .text_color(rgb(MUTED))
                        .truncate()
                        .child(reply_excerpt(note.text)),
                )
                .child(chevron(IconName::ChevronRight))
                .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                .hover_fill(HOVER);
            return row().justify_end().child(bubble.max_w(cap).child(line));
        }
        let visit = Button::new(SharedString::from(format!("message-chat-{chat}-{turn}")))
            .debug_selector(|| format!("message-chat-{pane}-{turn}"))
            .xsmall()
            .ghost()
            .child(label("Open chat", MUTED))
            .tooltip("Open chat · Shift-click to open beside")
            .on_click({
                let visit = cx.listener(Self::conversation_click(sender));
                move |event, w, cx| {
                    cx.stop_propagation();
                    visit(event, w, cx)
                }
            });
        let line = line
            .child(div().flex_1())
            .child(visit)
            .child(chevron(IconName::ChevronDown));
        let id = format!("message-{pane}-{chat}-{turn}");
        let text = self
            .markdown
            .reply(chat, message, &id, note.text, window, cx)
            .debug_selector(|| format!("message-text-{pane}-{turn}"));
        row().justify_end().child(
            bubble
                .w(cap)
                .child(line)
                .child(div().min_w_0().px(px(15.)).pb(px(12.)).child(text)),
        )
    }
}
