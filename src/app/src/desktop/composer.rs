use super::{
    Desktop, SendPrompt, options,
    view::{LINE, MUTED, PANEL, TEXT, icon, label, row, stack},
};
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme, Disableable, IconName, Sizable,
    button::{Button, ButtonVariants},
    input::Input,
};

impl Desktop {
    pub(super) fn composer(&self, column: Pixels, cx: &mut Context<Self>) -> Div {
        let chat = &self.chats[self.active];
        let has_text = !self.input.read(cx).value().trim().is_empty();
        let retry = chat.transcript.retry.as_ref().filter(|_| chat.busy);
        let container = stack().w_full().flex_none().items_center();
        let mut panel = stack().w(column).min_w_0().gap_2();
        if let Some(error) = &chat.error {
            panel = panel.child(notice("chat-error", error, 0xf0aaa2));
        }
        if let Some(parent) = chat.parent
            && chat.agent
            && !chat.accepts_input
        {
            return container.py_3().child(
                panel.child(
                    row()
                        .gap_2()
                        .child(label(format!("Subagent · {}", chat.status), MUTED).flex_1())
                        .child(
                            Button::new("refresh-agent")
                                .small()
                                .ghost()
                                .label("Refresh")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.select(this.active, window, cx)
                                })),
                        )
                        .child(
                            Button::new("parent")
                                .small()
                                .label("Parent chat")
                                .icon(IconName::ArrowLeft)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.select(parent, window, cx)
                                })),
                        ),
                ),
            );
        }
        if let Some(status) = retry {
            panel = panel.child(notice("chat-retry", status, MUTED));
        }
        if let Some((preview, _)) = chat.approvals.front() {
            panel = panel.child(self.approval(preview, cx));
        }
        let action = if chat.busy {
            Button::new("stop")
                .child(div().size(px(10.)).rounded(px(2.)).bg(rgb(PANEL)))
                .tooltip(if chat.stopping { "Stopping…" } else { "Stop" })
                .disabled(chat.stopping)
                .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
        } else {
            let resume = chat.resumable && !has_text;
            Button::new("send")
                .icon(if resume {
                    IconName::Redo
                } else {
                    IconName::ArrowUp
                })
                .tooltip(if resume { "Resume" } else { "Send" })
                .disabled(!has_text && !resume)
                .on_click(cx.listener(|this, _, window, cx| this.send(&SendPrompt, window, cx)))
        }
        .primary()
        .rounded(px(14.))
        .size(px(28.))
        .p_0();
        let box_ = row()
            .key_context("Composer")
            .w_full()
            .items_end()
            .gap_2()
            .bg(rgb(PANEL))
            .border_1()
            .border_color(rgb(LINE))
            .rounded_lg()
            .p(px(6.))
            .child(
                Input::new(&self.input)
                    .appearance(false)
                    .flex_1()
                    .min_w_0()
                    .px(px(6.))
                    .py(px(3.)),
            )
            .child(action);
        let footer = row()
            .w_full()
            .justify_end()
            .gap_2()
            .font_family(".SystemUIFont")
            .when(chat.agent, |el| {
                el.child(label(format!("Message agent · {}", chat.status), MUTED))
            })
            .when(!chat.agent, |el| el.child(self.agent_picker(cx)))
            .child(self.context_meter());
        container.py_2().child(panel.child(box_).child(footer))
    }

    /// What the chat runs, and the way to its settings. A turn keeps the
    /// settings it started with, so they open once it ends.
    fn agent_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let chat = &self.chats[self.active];
        let config = chat.shown();
        let agent = crate::label(&config);
        let mut words = vec![agent.clone()];
        if agent != *config.model() {
            words.push(config.model().clone());
        }
        let chosen = config.values().map(|values| values.reasoning);
        let chosen = chosen.unwrap_or_default();
        let effort = options::effort(chat.served.as_ref(), &chosen);
        if !effort.is_empty() {
            words.push(options::effort_name(effort));
        }
        let name = label(words.join(" · "), TEXT)
            .text_size(px(13.))
            .line_height(px(18.))
            .h(px(18.))
            .max_w(px(320.))
            .truncate();
        if chat.busy || (chat.options.is_none() && !chat.can_configure) {
            return row()
                .gap_1()
                .child(icon(IconName::Bot, 15.).text_color(rgb(MUTED)))
                .child(name)
                .into_any_element();
        }
        Button::new("agent")
            .small()
            .ghost()
            .tooltip("Agent and settings")
            .disabled(chat.configuring)
            .child(name)
            .child(icon(IconName::ChevronUp, 14.))
            .on_click(cx.listener(|this, _, window, cx| this.toggle_panel(window, cx)))
            .into_any_element()
    }

    fn approval(&self, preview: &str, cx: &mut Context<Self>) -> Div {
        let mut choices = row().gap_2().child(label("Allow this action?", TEXT));
        for (name, allow) in [("Deny", false), ("Allow once", true)] {
            choices = choices.child(Button::new(name).small().label(name).on_click(cx.listener(
                move |this, _, _, cx| {
                    if let Some((_, answer)) = this.chats[this.active].approvals.pop_front() {
                        let _ = answer.send(allow);
                    }
                    cx.notify();
                },
            )));
        }
        stack()
            .p_3()
            .gap_2()
            .bg(rgb(PANEL))
            .rounded_md()
            .child(
                div()
                    .id("approval-preview")
                    .max_h(px(140.))
                    .overflow_y_scroll()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_size(px(13.))
                    .child(preview.to_owned()),
            )
            .child(choices)
    }
}

fn notice(id: &'static str, text: &str, color: u32) -> Stateful<Div> {
    div()
        .id(id)
        .max_h(px(90.))
        .overflow_y_scroll()
        .text_size(px(13.))
        .text_color(rgb(color))
        .child(text.to_owned())
}
