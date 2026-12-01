use super::{
    Desktop, SendPrompt,
    view::{COLUMN, LINE, MUTED, PANEL, TEXT, icon, label, row, stack},
};
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme, Disableable, IconName, Sizable,
    button::{Button, ButtonVariants},
    input::Input,
};

impl Desktop {
    pub(super) fn composer(&self, cx: &mut Context<Self>) -> Div {
        let chat = &self.chats[self.active];
        let pending = chat.pending();
        let queued = chat
            .controls
            .as_ref()
            .is_some_and(|controls| controls.queued());
        let has_text = !self.input.read(cx).value().trim().is_empty();
        let can_send = if chat.busy {
            has_text && !queued
        } else {
            pending || has_text
        };
        let mut panel = stack().w_full().max_w(px(COLUMN)).gap_2();
        if let Some(error) = &chat.error {
            panel = panel.child(notice("chat-error", error, 0xf0aaa2));
        }
        if let Some(status) = &chat.retry {
            panel = panel.child(notice("chat-retry", status, MUTED));
        }
        if let Some((preview, _)) = &chat.approval {
            panel = panel.child(self.approval(preview, cx));
        }
        let state_label = if chat.approval.is_some() {
            "Waiting for approval"
        } else if chat.stopping {
            "Stopping…"
        } else if chat.retry.is_some() {
            "Retrying…"
        } else if queued {
            "Sends when this step ends"
        } else if chat.busy {
            "Working…"
        } else if pending {
            "Unfinished turn"
        } else if cfg!(target_os = "macos") {
            "⌘ Enter to send"
        } else {
            "Ctrl + Enter to send"
        };
        let submit = Button::new("send")
            .small()
            .primary()
            .label(if pending && !chat.busy {
                "Resume"
            } else {
                "Send"
            })
            .icon(IconName::ArrowUp)
            .disabled(!can_send)
            .on_click(cx.listener(|this, _, window, cx| this.send(&SendPrompt, window, cx)));
        let controls = row()
            .gap_2()
            .child(icon(IconName::Bot, 15.).text_color(rgb(MUTED)))
            .child(
                div()
                    .flex_1()
                    .truncate()
                    .text_size(px(12.))
                    .text_color(rgb(MUTED))
                    .child(chat.profile.clone()),
            )
            .child(label(state_label, MUTED))
            .when(chat.busy, |el| {
                el.child(
                    Button::new("stop")
                        .small()
                        .label("Stop")
                        .icon(IconName::CircleX)
                        .disabled(chat.stopping)
                        .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                )
            })
            .child(submit);
        let box_ = stack()
            .w_full()
            .gap_2()
            .bg(rgb(PANEL))
            .border_1()
            .border_color(rgb(LINE))
            .rounded_lg()
            .p_3()
            .child(
                Input::new(&self.input)
                    .appearance(false)
                    .disabled(if chat.busy { queued } else { pending }),
            )
            .child(controls);
        stack()
            .w_full()
            .flex_none()
            .items_center()
            .px_5()
            .pt_2()
            .pb_5()
            .when(!chat.transcript.turns.is_empty(), |el| el.pl(px(72.)))
            .child(panel.child(box_))
    }

    fn approval(&self, preview: &str, cx: &mut Context<Self>) -> Div {
        let mut choices = row().gap_2().child(label("Allow this action?", TEXT));
        for (name, allow) in [("Deny", false), ("Allow once", true)] {
            choices = choices.child(Button::new(name).small().label(name).on_click(cx.listener(
                move |this, _, _, cx| {
                    if let Some((_, answer)) = this.chats[this.active].approval.take() {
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
