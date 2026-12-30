use super::super::view::{ACTIVE_CHAT, glyph};
use super::*;
use std::sync::{Arc, LazyLock};

const LILAC: u32 = 0xc3b6ff;
const BORDER: u32 = 0x3b3b3e;
const CONTROL: u32 = 0x2e2e30;

fn symbol(id: &'static str) -> impl IntoElement {
    static ICONS: LazyLock<[Arc<Image>; 6]> = LazyLock::new(|| {
        [
        "m13 2-10 12h8l-1 8 11-13h-9z",
        "m12 2 10 5-10 5L2 7ZM2 12l10 5 10-5M2 17l10 5 10-5",
        "M12 2 4 5v6c0 5 4 9 8 11 4-2 8-6 8-11V5Zm-3 9 2 2 4-4",
        "M14 6a5 5 0 0 0-3 6L4 19a2 2 0 0 0 3 3l7-7a6 6 0 0 0 7-7l-4 4-3-1-1-3 4-4a5 5 0 0 0-3 2Z",
        "M3 4h18v16H3ZM3 9h18M7 6.5h.1m3 0h.1",
        "M8 2v6H2m20 0h-6V2M2 16h6v6m8 0v-6h6M8 8 3 3m13 5 5-5M8 16l-5 5m13-5 5 5",
    ].map(|path|glyph(path,0xaaaab3))
    });
    let n = match id {
        "fast" => 0,
        "harness" => 1,
        "permissions" => 2,
        "tools" => 3,
        "window" => 4,
        "compaction" => 5,
        _ => unreachable!(),
    };
    img(ICONS[n].clone()).size(px(17.)).flex_none()
}

fn dot(changed: bool) -> Option<Div> {
    changed.then(|| {
        div()
            .size(px(6.))
            .flex_none()
            .rounded_full()
            .bg(rgb(ACTIVE_CHAT))
    })
}

pub(super) fn toggle(on: bool) -> Div {
    row()
        .flex_none()
        .w(px(31.))
        .h(px(18.))
        .rounded_full()
        .px(px(3.))
        .bg(rgb(if on { LILAC } else { 0x505054 }))
        .when(on, |el| el.justify_end())
        .child(
            div()
                .size(px(12.))
                .rounded_full()
                .bg(rgb(if on { 0x2d253b } else { TEXT })),
        )
}

fn control(id: &'static str, text: impl Into<SharedString>, primary: bool) -> Stateful<Div> {
    row()
        .id(id)
        .debug_selector(|| id.to_owned())
        .cursor_pointer()
        .rounded(px(8.))
        .justify_center()
        .h(px(34.))
        .px(px(if primary { 16. } else { 8. }))
        .when(primary, |el| el.bg(rgb(LILAC)).min_w(px(80.)))
        .hover(move |el| el.bg(rgb(if primary { 0xd5ccff } else { HOVER })))
        .child(
            label(text, if primary { 0x241d35 } else { MUTED })
                .text_size(px(13.))
                .truncate(),
        )
}

fn group() -> Div {
    stack()
        .border_t_1()
        .border_color(rgb(BORDER))
        .py(px(7.))
        .flex_none()
}

fn setting(id: &'static str, title: &'static str, changed: bool) -> Stateful<Div> {
    row()
        .id(id)
        .debug_selector(|| format!("panel-{id}"))
        .mx(-px(8.))
        .px_2()
        .gap_2()
        .h(px(40.))
        .flex_none()
        .rounded(px(8.))
        .cursor_pointer()
        .hover(|el| el.bg(rgb(HOVER)))
        .child(symbol(id))
        .child(
            label(title, TEXT)
                .text_size(px(14.))
                .font_weight(FontWeight::NORMAL),
        )
        .children(dot(changed))
}

fn restore(
    id: &'static str,
    field: Field,
    changed: &Overrides,
    cx: &mut Context<Desktop>,
) -> Option<Button> {
    changed.has(&[field]).then(|| {
        Button::new(id)
            .xsmall()
            .ghost()
            .icon(IconName::Undo2)
            .tooltip("Use agent default")
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.stage(vec![Edit::Reset(field)], false, window, cx);
            }))
    })
}

fn current<T>(choices: &[Choice<T>]) -> String {
    choices
        .iter()
        .find(|c| c.selected)
        .map(|c| c.label.clone())
        .unwrap_or_else(|| "Automatic".into())
}

struct Overrides(Vec<Field>);
impl Overrides {
    fn new(draft: &AgentConfig) -> Self {
        Self(
            draft
                .inspect()
                .into_iter()
                .filter(|v| v.explicit)
                .map(|v| v.field)
                .collect(),
        )
    }

    fn has(&self, fields: &[Field]) -> bool {
        fields.iter().any(|f| self.0.contains(f))
    }

    fn groups(&self) -> Vec<&'static [Field]> {
        // Reset the active model's fields before switching back to the agent's model.
        let groups: [&[Field]; 8] = [
            &[Field::Reasoning],
            &[Field::Speed],
            Page::Context.fields(),
            Page::Harness.fields(),
            Page::Permissions.fields(),
            Page::Compaction.fields(),
            Page::Tools.fields(),
            Page::Models.fields(),
        ];
        groups
            .into_iter()
            .filter(|fields| self.has(fields))
            .collect()
    }
}

impl Desktop {
    pub(in crate::desktop) fn panel_layer(
        &self,
        panel: &Panel,
        viewport: Size<Pixels>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let anchor = self.tabs[&self.focused].composer_bounds.get();
        let usage = panel.page == Page::Usage;
        let accounts = if usage {
            self.usage_groups(panel)
        } else {
            vec![]
        };
        let width = px(if usage { 392. } else { 464. }).min((viewport.width - px(16.)).max(px(1.)));
        let margin = if width < px(400.) { px(14.) } else { px(20.) };
        let right = (viewport.width - anchor.right() + px(26.))
            .clamp(px(8.), (viewport.width - width - px(8.)).max(px(8.)));
        let top_room = (viewport.height - px(56.)).max(px(1.));
        let bottom = (viewport.height - anchor.top() + px(14.))
            .clamp(px(8.), (top_room - px(340.)).max(px(8.)));
        let height = (top_room - bottom).min(px(610.)).max(px(1.));
        let page = panel.page;
        let changed = Overrides::new(&panel.draft);
        let heading = row()
            .h(px(58.))
            .px(margin)
            .flex_none()
            .gap_2()
            .when(page != Page::Settings && !usage, |el| {
                el.child(
                    Button::new("panel-back")
                        .small()
                        .ghost()
                        .icon(IconName::ArrowLeft)
                        .tooltip("Back")
                        .on_click(cx.listener(|this, _, w, cx| this.back_panel(w, cx))),
                )
            })
            .when(!usage, |el| {
                el.child(
                    label(page.title(), TEXT)
                        .flex_1()
                        .text_size(px(17.))
                        .font_weight(FontWeight::SEMIBOLD),
                )
            })
            .when(usage, |el| {
                el.child(self.usage_tabs(panel, accounts.len(), cx))
            })
            .child(
                Button::new("panel-close")
                    .small()
                    .ghost()
                    .icon(IconName::Close)
                    .tooltip(if usage {
                        "Close usage"
                    } else {
                        "Cancel changes"
                    })
                    .on_click(cx.listener(|this, _, w, cx| this.close_panel(w, cx))),
            );
        let body = match page {
            Page::Settings => self.settings_page(panel, &changed, cx),
            Page::Usage if panel.usage.providers => self.providers_page(panel, &accounts, cx),
            Page::Usage => self.usage_page(panel, &changed, cx),
            _ => self.choices_page(panel, cx),
        };
        let sheet = stack()
            .id("panel")
            .debug_selector(|| "chat-settings".into())
            .track_focus(&panel.focus)
            .key_context("ChatSettings")
            .on_action(
                cx.listener(|this, _: &crate::desktop::ApplySettings, w, cx| {
                    this.apply_panel(w, cx)
                }),
            )
            .absolute()
            .right(right)
            .bottom(bottom)
            .w(width)
            .max_h(height)
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .bg(rgb(0x232324))
            .border_1()
            .border_color(rgb(0x424245))
            .rounded(px(18.))
            .shadow_lg()
            .overflow_hidden()
            .font_family(".SystemUIFont")
            .text_size(px(14.))
            .line_height(px(20.))
            .child(heading)
            .when(page.filter().is_some(), |el| {
                el.child(
                    div()
                        .px(margin)
                        .pb_2()
                        .flex_none()
                        .child(Input::new(&self.filter).small()),
                )
            })
            .child(
                stack()
                    .id((
                        "settings-body",
                        if usage && panel.usage.providers {
                            usize::MAX
                        } else {
                            page as usize
                        },
                    ))
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(margin)
                    .child(body.flex_none()),
            )
            .when_some(panel.error.clone(), |el, err| {
                el.child(
                    div()
                        .px(margin)
                        .py_1()
                        .text_size(px(12.))
                        .text_color(rgb(0xf0aaa2))
                        .child(err),
                )
            })
            .when(
                !usage || self.chats[self.pane_index(self.focused)].can_edit_settings(),
                |el| el.child(self.panel_footer(panel, &changed, cx).px(margin)),
            );
        div()
            .id("panel-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, w, cx| this.dismiss_panel(w, cx)),
            )
            .child(sheet)
    }

    fn panel_footer(&self, panel: &Panel, changed: &Overrides, cx: &mut Context<Self>) -> Div {
        let footer = row()
            .flex_none()
            .py_3()
            .gap_1()
            .border_t_1()
            .border_color(rgb(BORDER))
            .bg(rgb(0x202021));
        let page = panel.page;
        if page == Page::Settings {
            let groups = changed.groups();
            let n = groups.len();
            let footer =
                if n == 0 {
                    footer.child(label("Using agent defaults", MUTED).min_w_0().truncate())
                } else {
                    let name = format!("Reset {n} override{}", if n == 1 { "" } else { "s" });
                    footer.child(control("panel-reset", name, false).min_w_0().on_click(
                        cx.listener(move |this, _, w, cx| {
                            let edits = groups
                                .iter()
                                .flat_map(|fields| fields.iter().copied().map(Edit::Reset))
                                .collect();
                            this.stage(edits, false, w, cx)
                        }),
                    ))
                };
            return footer
                .child(div().flex_1())
                .child(
                    control("panel-cancel", "Cancel", false)
                        .flex_none()
                        .on_click(cx.listener(|this, _, w, cx| this.close_panel(w, cx))),
                )
                .child(
                    control(
                        "panel-apply",
                        if self.chats[self.active].busy
                            && !panel.edits.is_empty()
                            && !self.chats[self.active]
                                .shown()
                                .differs_only_in_permissions(&panel.draft)
                        {
                            "Apply and continue"
                        } else {
                            "Apply"
                        },
                        true,
                    )
                    .flex_none()
                    .on_click(cx.listener(|this, _, w, cx| this.apply_panel(w, cx))),
                );
        }
        let hint = match page {
            Page::Tools => {
                let grants = panel.grants(self);
                format!(
                    "{} of {} enabled",
                    grants.iter().filter(|g| g.selected).count(),
                    grants.len()
                )
            }
            Page::Agents => "Choosing an agent loads its defaults.".into(),
            Page::Usage if panel.usage.providers => "Only accounts active in this chat".into(),
            Page::Usage => "Estimated next input".into(),
            _ => "For this chat".into(),
        };
        let done = matches!(page, Page::Tools | Page::Usage);
        footer
            .child(label(hint, MUTED).min_w_0().flex_1().truncate())
            .when(changed.has(page.fields()), |el| {
                el.child(
                    control("panel-restore", "Use agent default", false).on_click(cx.listener(
                        move |this, _, w, cx| {
                            this.stage(
                                page.fields().iter().copied().map(Edit::Reset).collect(),
                                true,
                                w,
                                cx,
                            )
                        },
                    )),
                )
            })
            .child(
                control(
                    "panel-done",
                    if page == Page::Usage {
                        "Settings"
                    } else if done {
                        "Done"
                    } else {
                        "Back"
                    },
                    done && page != Page::Usage,
                )
                .on_click(cx.listener(|this, _, w, cx| this.show_page(Page::Settings, w, cx))),
            )
    }

    fn settings_page(&self, panel: &Panel, changed: &Overrides, cx: &mut Context<Self>) -> Div {
        let config = &panel.draft;
        let served = panel.served(self);
        let Ok(values) = config.values() else {
            return stack().child(label("These settings can’t be read.", MUTED));
        };
        let field = |page: Page,
                     id: &'static str,
                     name: String,
                     mark: IconName,
                     color: u32,
                     cx: &mut Context<Self>| {
            stack()
                .min_w_0()
                .gap_1()
                .child(label(page.title(), 0xb2b2b8))
                .child(
                    row()
                        .id(id)
                        .debug_selector(|| id.to_owned())
                        .gap_2()
                        .px(px(10.))
                        .h(px(42.))
                        .border_1()
                        .border_color(rgb(0x414144))
                        .rounded(px(8.))
                        .bg(rgb(CONTROL))
                        .cursor_pointer()
                        .hover(|el| el.bg(rgb(0x37373b)).border_color(rgb(0x545457)))
                        .child(icon(mark, 17.).text_color(rgb(color)))
                        .child(
                            label(name, TEXT)
                                .min_w_0()
                                .flex_1()
                                .text_size(px(14.))
                                .truncate(),
                        )
                        .children(dot(changed.has(page.fields())))
                        .child(icon(IconName::ChevronDown, 14.).text_color(rgb(MUTED)))
                        .on_click(cx.listener(move |this, _, w, cx| this.show_page(page, w, cx))),
                )
        };
        let agent = config.spec().metadata["label"].as_str().unwrap_or("Custom");
        let model = served.map_or(config.model(), |model| &model.name);
        let claude = panel.provider.starts_with("claude");
        let fields = row()
            .gap(px(10.))
            .child(
                field(
                    Page::Agents,
                    "panel-agent",
                    agent.into(),
                    IconName::User,
                    LILAC,
                    cx,
                )
                .w(relative(0.37)),
            )
            .child(
                field(
                    Page::Models,
                    "panel-model",
                    model.clone(),
                    if claude {
                        IconName::Asterisk
                    } else {
                        IconName::Bot
                    },
                    if claude { 0xf3ae8b } else { 0x9dd3c1 },
                    cx,
                )
                .flex_1(),
            );
        let mut main = stack().gap_3().pb(px(15.)).child(fields);
        let efforts = options::efforts(served, &values.reasoning);
        if !efforts.is_empty() {
            let mut bar = row()
                .p(px(3.))
                .gap(px(2.))
                .bg(rgb(0x19191a))
                .rounded(px(9.));
            for (i, choice) in efforts.into_iter().enumerate() {
                let selected = choice.selected;
                bar = bar.child(
                    row()
                        .id(("reasoning", i))
                        .debug_selector(|| format!("reasoning-{i}"))
                        .h(px(32.))
                        .flex_1()
                        .min_w_0()
                        .rounded(px(6.))
                        .justify_center()
                        .cursor_pointer()
                        .when(selected, |el| {
                            el.bg(rgb(0x423b56)).border_1().border_color(rgb(0x63577e))
                        })
                        .when(!selected, |el| el.hover(|el| el.bg(rgb(HOVER))))
                        .child(
                            label(choice.label, if selected { 0xe2daff } else { 0xb9b9c0 })
                                .text_size(px(13.))
                                .truncate(),
                        )
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if !selected {
                                this.stage(
                                    vec![Edit::Reasoning(choice.value.clone())],
                                    false,
                                    w,
                                    cx,
                                );
                            }
                        })),
                );
            }
            main = main.child(
                stack()
                    .gap_1()
                    .child(
                        row()
                            .gap_2()
                            .child(label("Reasoning", 0xb2b2b8))
                            .children(dot(changed.has(&[Field::Reasoning])))
                            .children(restore("reset-reasoning", Field::Reasoning, changed, cx)),
                    )
                    .child(bar),
            );
        }
        let mut rows = group();
        if let Some(on) = options::fast(served, values.speed) {
            rows = rows.child(
                setting("fast", "Fast mode", changed.has(&[Field::Speed]))
                    .child(div().flex_1())
                    .children(restore("reset-fast", Field::Speed, changed, cx))
                    .child(toggle(on))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.stage(
                            vec![Edit::Speed(if on { Speed::Standard } else { Speed::Fast })],
                            false,
                            w,
                            cx,
                        )
                    })),
            );
        }
        let harness = current(&options::harnesses(served, &values.harness));
        let count = panel.grants(self).iter().filter(|g| g.selected).count();
        rows = rows
            .child(self.setting_row(Page::Harness, "harness", harness, changed, cx))
            .child(self.setting_row(
                Page::Permissions,
                "permissions",
                current(&options::permissions(values.permissions)),
                changed,
                cx,
            ))
            .child(self.setting_row(
                Page::Tools,
                "tools",
                format!("{count} enabled"),
                changed,
                cx,
            ));
        stack()
            .child(main)
            .child(rows)
            .child(self.context_rows(panel, changed, cx))
    }

    fn setting_row(
        &self,
        page: Page,
        id: &'static str,
        value: String,
        changed: &Overrides,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        setting(id, page.title(), changed.has(page.fields()))
            .child(
                label(value, 0xb8b8be)
                    .flex_1()
                    .min_w_0()
                    .text_right()
                    .truncate()
                    .text_size(px(13.)),
            )
            .child(icon(IconName::ChevronRight, 14.).text_color(rgb(MUTED)))
            .on_click(cx.listener(move |this, _, w, cx| this.show_page(page, w, cx)))
    }

    fn context_rows(&self, panel: &Panel, changed: &Overrides, cx: &mut Context<Self>) -> Div {
        let Ok(values) = panel.draft.values() else {
            return stack();
        };
        let window = options::window(panel.served(self), values.context).map_or_else(
            || "Model default".into(),
            |n| format!("{} tokens", options::size(n)),
        );
        group()
            .child(self.setting_row(Page::Context, "window", window, changed, cx))
            .child(self.setting_row(
                Page::Compaction,
                "compaction",
                current(&options::summaries(values.compaction)),
                changed,
                cx,
            ))
    }

    fn usage_page(&self, panel: &Panel, changed: &Overrides, cx: &mut Context<Self>) -> Div {
        stack()
            .gap_3()
            .child(self.usage_meter(self.focused).details())
            .when(
                self.chats[self.pane_index(self.focused)].can_edit_settings(),
                |el| el.child(self.context_rows(panel, changed, cx)),
            )
            .pb_2()
    }
}
