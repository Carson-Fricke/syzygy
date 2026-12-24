use super::motion::Button;
use super::{
    Desktop, SendPrompt, options,
    view::{LINE, MUTED, PANEL, TEXT, icon, label, row, stack},
};
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme, Disableable, IconName, Sizable, button::ButtonVariants, input::Input,
};

impl Desktop {
    pub(super) fn composer(&self, id: usize, column: Pixels, cx: &mut Context<Self>) -> Div {
        let tab = &self.tabs[&id];
        let index = tab.page.index;
        let chat = &self.chats[index];
        let has_text = !tab.input.read(cx).value().trim().is_empty();
        let retry = chat.transcript.retry.as_ref().filter(|_| chat.busy);
        let container = stack().w_full().flex_none().items_center();
        let mut panel = stack().w(column).min_w_0().gap_2();
        if let Some(error) = &chat.error {
            panel = panel.child(notice("chat-error", error, 0xf0aaa2));
        }
        let destination = self.destination(id);
        let target = destination.label();
        if let super::Destination::Agent(i) | super::Destination::Parent(i, _) = &destination
            && *i != index
            && let Some(error) = &self.chats[*i].error
        {
            panel = panel.child(notice("target-error", error, 0xf0aaa2));
        }
        let stale = tab
            .draft_target
            .as_ref()
            .is_some_and(|old| *old != destination);
        if stale {
            panel = panel.child(
                row()
                    .gap_1()
                    .flex_wrap()
                    .child(label("Destination changed. Draft held.", 0xe9bc79))
                    .child(
                        Button::new("retarget")
                            .small()
                            .label("Use new destination")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let dest = this.destination(id);
                                this.tabs.get_mut(&id).unwrap().draft_target = Some(dest);
                                cx.notify();
                            })),
                    ),
            );
        }
        if let Some(status) = retry {
            panel = panel.child(notice("chat-retry", status, MUTED));
        }
        if let Some((preview, _)) = chat.approvals.front() {
            panel = panel.child(self.approval(index, preview, cx));
        }
        let action = if chat.busy && !has_text {
            Button::new("stop")
                .child(div().size(px(10.)).rounded(px(2.)).bg(rgb(PANEL)))
                .tooltip(if chat.stopping { "Stopping…" } else { "Stop" })
                .disabled(chat.stopping)
                .on_click(cx.listener(move |this, _, _, cx| this.stop(index, cx)))
        } else {
            let resume = chat.resumable && !has_text;
            Button::new("send")
                .icon(if resume {
                    IconName::Redo
                } else {
                    IconName::ArrowUp
                })
                .tooltip(if resume { "Resume" } else { "Send" })
                .disabled(stale || (!has_text && !resume))
                .on_click(cx.listener(move |this, _, window, cx| this.send(id, window, cx)))
        }
        .primary()
        .rounded(px(14.))
        .size(px(28.))
        .p_0();
        let box_ = row()
            .debug_selector(|| format!("composer-{id}"))
            .key_context("Composer")
            .on_action(
                cx.listener(move |this, _: &SendPrompt, window, cx| this.send(id, window, cx)),
            )
            .w_full()
            .items_end()
            .gap_2()
            .bg(rgb(PANEL))
            .border_1()
            .border_color(rgb(LINE))
            .rounded_lg()
            .p(px(6.))
            .child(
                Input::new(&tab.input)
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
            .when_some(target, |el, text| el.child(label(text, MUTED).truncate()))
            .when(!chat.agent && chat.workflow.is_none(), |el| {
                el.child(self.agent_picker(id, column, cx))
            })
            .when(chat.workflow.is_none(), |el| {
                el.child(self.context_meter(id))
            });
        container.py_2().child(panel.child(box_).child(footer))
    }

    /// What the chat runs, and the way to its settings. A turn keeps the
    /// settings it started with, so they open once it ends.
    fn agent_picker(&self, id: usize, column: Pixels, cx: &mut Context<Self>) -> AnyElement {
        let chat = &self.chats[self.tabs[&id].page.index];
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
            .max_w((column - px(95.)).clamp(px(48.), px(320.)))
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
            .on_click(cx.listener(move |this, _, window, cx| {
                this.focus_tab(id, cx);
                this.toggle_panel(window, cx)
            }))
            .into_any_element()
    }

    fn approval(&self, index: usize, preview: &str, cx: &mut Context<Self>) -> Div {
        let mut choices = row().gap_2().child(label("Allow this action?", TEXT));
        for (name, allow) in [("Deny", false), ("Allow once", true)] {
            choices = choices.child(Button::new(name).small().label(name).on_click(cx.listener(
                move |this, _, _, cx| {
                    if let Some((_, answer)) = this.chats[index].approvals.pop_front() {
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
