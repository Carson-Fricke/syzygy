//! Messages from other agents. One line until it is opened.
use super::*;
use crate::desktop::turn_selector::reply_excerpt;
use gpui_component::tooltip::Tooltip;

const EDGE: u32 = 0x3b3b3f;
const FILL: u32 = 0x1f1f21;

pub(super) struct Note<'a> {
    pub chat: usize,
    pub sender: &'a str,
    pub text: &'a str,
    pub marked: bool,
}

impl Desktop {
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
        let toggle = cx.listener(move |this, _: &ClickEvent, _, cx| {
            let set = &mut this.tabs.get_mut(&pane).unwrap().messages;
            if !set.remove(&key) {
                set.insert(key);
            }
            cx.notify();
        });
        let line = row()
            .id(SharedString::from(format!("message-{chat}-{turn}")))
            .debug_selector(|| format!("message-{pane}-{turn}"))
            .h(px(32.))
            .min_w_0()
            .gap_2()
            .px(px(11.))
            .rounded(px(15.))
            .cursor_pointer()
            .on_click(toggle)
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
