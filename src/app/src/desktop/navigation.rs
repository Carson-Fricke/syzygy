//! Workspace-level commands. All entry points select the same tab objects.
use super::{
    layout::Axis,
    motion::{Button, HoverExt},
    view::{HOVER, LINE, MUTED, PANEL, TEXT, label, row, stack},
    *,
};
use gpui_component::{IconName, Sizable, button::ButtonVariants, input::Input};

impl Desktop {
    pub(super) fn split_right(&mut self, _: &SplitRight, w: &mut Window, cx: &mut Context<Self>) {
        self.split(self.focused, Axis::Across, w, cx)
    }
    pub(super) fn split_down(&mut self, _: &SplitDown, w: &mut Window, cx: &mut Context<Self>) {
        self.split(self.focused, Axis::Down, w, cx)
    }
    pub(super) fn close_current(&mut self, _: &CloseTab, w: &mut Window, cx: &mut Context<Self>) {
        self.close_tab(self.focused, w, cx)
    }
    pub(super) fn group_one(&mut self, _: &GroupOne, w: &mut Window, cx: &mut Context<Self>) {
        self.goto_group(0, w, cx)
    }
    pub(super) fn group_two(&mut self, _: &GroupTwo, w: &mut Window, cx: &mut Context<Self>) {
        self.goto_group(1, w, cx)
    }
    pub(super) fn group_three(&mut self, _: &GroupThree, w: &mut Window, cx: &mut Context<Self>) {
        self.goto_group(2, w, cx)
    }
    pub(super) fn next_tab(&mut self, _: &NextTab, w: &mut Window, cx: &mut Context<Self>) {
        self.step_tab(1, w, cx)
    }
    pub(super) fn previous_tab(&mut self, _: &PreviousTab, w: &mut Window, cx: &mut Context<Self>) {
        self.step_tab(-1, w, cx)
    }
    fn goto_group(&mut self, i: usize, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(&id) = self.layout.visible().get(i) {
            self.open_tab(id, w, cx)
        }
    }
    fn step_tab(&mut self, d: isize, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(Layout::Group { tabs, selected }) = self.layout.group_for(self.focused) {
            let i = tabs.iter().position(|t| *t == *selected).unwrap();
            let id = tabs[(i as isize + d).rem_euclid(tabs.len() as isize) as usize];
            self.open_tab(id, w, cx)
        }
    }
    pub(super) fn preset(&mut self, count: usize, w: &mut Window, cx: &mut Context<Self>) {
        let mut ids = self.layout.visible();
        ids.extend(
            self.layout
                .ids()
                .into_iter()
                .filter(|id| !self.mounted.contains(id)),
        );
        while ids.len() < count {
            ids.push(self.make_tab(self.tabs[&self.focused].page.clone(), w, cx))
        }
        let mut layout = Layout::group(ids[0]);
        for (n, &id) in ids.iter().enumerate().skip(1) {
            let (anchor, where_to) = if n < count {
                let axis = if n == 1 { Axis::Across } else { Axis::Down };
                (ids[n - 1], layout::Placement::Edge(axis, false))
            } else {
                (ids[0], layout::Placement::InGroup)
            };
            layout.dock(id, anchor, where_to);
        }
        layout.select(ids[0]);
        layout.select(self.focused);
        self.layout = layout;
        self.open_tab(self.focused, w, cx)
    }
    pub(super) fn sidebar_toggle(&self, cx: &mut Context<Self>) -> Div {
        row().gap_1().child(
            Button::new("toggle-sidebar")
                .small()
                .ghost()
                .icon(IconName::PanelLeft)
                .tooltip("Toggle sidebar")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.sidebar_width = if this.sidebar_width == Some(px(12.)) {
                        None
                    } else {
                        Some(px(12.))
                    };
                    this.save_layout();
                    cx.notify()
                })),
        )
    }

    pub(super) fn header_tools(&self, cx: &mut Context<Self>) -> Div {
        let mut tools = row().debug_selector(|| "pane-presets".into()).gap_1();
        let visible = self.layout.visible().len();
        for (n, icon, tip) in [
            (1, IconName::Frame, "Single group"),
            (2, IconName::PanelRight, "Two columns"),
            (3, IconName::LayoutDashboard, "Three panes"),
        ] {
            tools = tools.child(
                Button::new(("preset", n))
                    .small()
                    .ghost()
                    .icon(icon)
                    .when(n == visible, |b| b.bg(rgb(0x35343d)))
                    .tooltip(tip)
                    .on_click(cx.listener(move |this, _, w, cx| this.preset(n, w, cx))),
            );
        }
        row()
            .gap_1()
            .flex_none()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(tools)
            .child(div().w(px(1.)).h(px(16.)).bg(rgb(LINE)).mx_1())
            .child(
                div().debug_selector(|| "open-settings".into()).child(
                    Button::new("open-settings")
                        .small()
                        .ghost()
                        .icon(IconName::Settings)
                        .tooltip(if cfg!(target_os = "macos") {
                            "Settings · ⌘,"
                        } else {
                            "Settings · Ctrl+,"
                        })
                        .on_click(
                            cx.listener(|this, _, w, cx| this.open_settings(&OpenSettings, w, cx)),
                        ),
                ),
            )
    }
    pub(super) fn quick_open(&mut self, _: &QuickOpen, w: &mut Window, cx: &mut Context<Self>) {
        self.panel = None;
        self.searching = true;
        self.search.update(cx, |s, cx| {
            s.set_value("", w, cx);
            s.focus(w, cx)
        });
        cx.notify()
    }
    pub(super) fn results(&self, cx: &App) -> Vec<usize> {
        let query = self.search.read(cx).value().trim().to_lowercase();
        self.chats
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                !c.removed
                    && format!(
                        "{} {} {}",
                        self.workspaces[c.workspace].name(),
                        c.title,
                        c.id
                    )
                    .to_lowercase()
                    .contains(&query)
            })
            .map(|(i, _)| i)
            .rev()
            .collect()
    }
    pub(super) fn search_layer(&self, cx: &mut Context<Self>) -> Div {
        let mut hits = stack()
            .id("search-hits")
            .max_h(px(300.))
            .overflow_y_scroll()
            .gap_1();
        let results = self.results(cx);
        if results.is_empty() {
            hits = hits.child(label("No matching chats or runs", MUTED))
        }
        for i in results {
            let chat = &self.chats[i];
            hits = hits.child(
                row()
                    .id(("result", i))
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover_fill(HOVER)
                    .child(chat.symbol(false, false))
                    .child(label(chat.title.clone(), TEXT).flex_1().truncate())
                    .child(label(self.workspaces[chat.workspace].name(), MUTED))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.open_page(i.into(), w.modifiers().shift, w, cx)
                    })),
            );
        }
        stack()
            .absolute()
            .inset_0()
            .items_center()
            .pt(px(52.))
            .font_family(".SystemUIFont")
            .child(
                div()
                    .id("cancel-search")
                    .absolute()
                    .inset_0()
                    .bg(rgba(0x00000055))
                    .occlude()
                    .on_click(cx.listener(|this, _, w, cx| this.dismiss(&Dismiss, w, cx))),
            )
            .child(
                stack()
                    .w(px(470.))
                    .rounded_lg()
                    .occlude()
                    .bg(rgb(PANEL))
                    .p_3()
                    .gap_2()
                    .child(Input::new(&self.search))
                    .child(hits)
                    .child(label("Enter to open · Shift-click to open beside", MUTED)),
            )
    }
}
