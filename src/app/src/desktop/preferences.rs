//! One window-wide settings surface. The workspace layout and its drafts stay mounted.
use super::{
    Desktop, Listing, OpenSettings,
    motion::Button,
    panel::field,
    providers,
    view::{self, HOVER, LINE, MUTED, PANEL, SIDEBAR, TEXT, icon, label, row, stack},
};
use crate::catalog::{
    hooks::HookEvent,
    library::{Item, Section},
    preferences::Preferences,
};
use gpui::{prelude::*, *};
use gpui_component::{
    Disableable, IconName, Selectable, Sizable,
    button::ButtonVariants,
    input::{Input, InputState},
    switch::Switch,
};
use std::collections::BTreeMap;

mod accounts;
mod collection;
mod definition;
mod hooks;
mod server;
mod user;

use definition::Draft;
const SPLIT_WIDTH: f32 = 875.;
#[cfg(all(test, feature = "desktop-tests"))]
#[path = "../../tests/unit/preferences.rs"]
mod tests;

#[derive(Clone, Copy)]
enum Exit {
    Back,
    Tabs,
    Chat { index: usize, beside: bool },
}

pub(super) struct Page {
    pub open: bool,
    pub nav_hidden: bool,
    pub focus: FocusHandle,
    section: Section,
    selected: BTreeMap<Section, String>,
    items: Vec<Item>,
    expanded: bool,
    pub prefs: Preferences,
    draft: Option<Draft>,
    discard: Option<Exit>,
    error: Option<String>,
    message: Option<String>,
    provider: Option<&'static str>,
    details: Option<accounts::Details>,
    busy: Option<&'static str>,
    key: Option<Entity<InputState>>,
    connected: BTreeMap<&'static str, bool>,
}

impl Page {
    pub(super) fn finish_agent(&mut self, w: &mut Window) {
        self.discard = None;
        w.focus(&self.focus);
    }

    pub fn new(cx: &mut App) -> Self {
        Self {
            open: false,
            nav_hidden: false,
            focus: cx.focus_handle(),
            section: Section::User,
            selected: BTreeMap::new(),
            items: vec![],
            expanded: false,
            prefs: Preferences::default(),
            draft: None,
            discard: None,
            error: None,
            message: None,
            provider: None,
            details: None,
            busy: None,
            key: None,
            connected: BTreeMap::new(),
        }
    }
    fn item(&self) -> Option<&Item> {
        let key = self.selected.get(&self.section)?;
        self.items.iter().find(|item| item.key == *key)
    }
    fn reset_detail(&mut self) {
        self.expanded = false;
        self.provider = None;
        self.details = None;
        self.key = None;
        self.message = None;
        self.error = None;
    }
    fn grid(&self) -> bool {
        self.prefs.grids.contains(self.section.title())
    }
}

fn symbol(section: Section) -> IconName {
    match section {
        Section::User => IconName::User,
        Section::Providers => IconName::Globe,
        Section::Agents => IconName::Bot,
        Section::Plugins => IconName::LayoutDashboard,
        Section::Skills => IconName::BookOpen,
        Section::Tools => IconName::Settings2,
        Section::Servers => IconName::Frame,
        Section::Hooks => IconName::SquareTerminal,
        Section::Workflows => IconName::Map,
    }
}

fn create_label(section: Section) -> Option<&'static str> {
    match section {
        Section::Agents => Some("New agent"),
        Section::Plugins => Some("New plugin"),
        Section::Skills => Some("New skill"),
        Section::Servers => Some("Add server"),
        Section::Hooks => Some("New hook"),
        Section::Workflows => Some("New workflow"),
        _ => None,
    }
}

fn description(section: Section) -> &'static str {
    match section {
        Section::Servers => {
            "Saving leaves the server disabled. Enable it after reviewing the connection and tool access."
        }
        Section::Plugins => {
            "Local plugins bundle Markdown instructions. Each enabled skill appears as plugin/skill. Saving disables the package until you enable it."
        }
        Section::Hooks => {
            "Run a command on user input, model output or desktop completion. Use an absolute executable path. Saving leaves the hook disabled."
        }
        Section::Workflows => {
            "Edit the workflow definition. Each phase must refer to a saved agent or a supported outcome."
        }
        Section::Skills => "Write instructions in Markdown. Assign the skill in Agents → Access.",
        _ => "",
    }
}

impl Desktop {
    pub(super) fn open_settings(
        &mut self,
        _: &OpenSettings,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_page.open {
            return;
        }
        self.panel = None;
        self.searching = false;
        self.settings_page.open = true;
        if self.editing {
            self.settings_page.section = Section::Agents;
        }
        w.focus(&self.settings_page.focus);
        self.reload_settings(None, cx);
    }

    pub(super) fn reload_settings(&mut self, selected: Option<String>, cx: &mut Context<Self>) {
        let page = &mut self.settings_page;
        page.message = None;
        page.error = None;
        match self.home.preferences() {
            Ok(p) => page.prefs = p,
            Err(e) => page.error = Some(e.to_string()),
        }
        if page.section == Section::Providers {
            page.connected = providers::names()
                .map(|id| (id, self.home.account(id).is_ok()))
                .collect();
        }
        page.items = match self.home.items(page.section) {
            Ok(items) => items,
            Err(e) => {
                page.error = Some(e.to_string());
                Vec::new()
            }
        };
        let wanted = selected.or_else(|| page.selected.get(&page.section).cloned());
        if let Some(item) = page
            .items
            .iter()
            .find(|i| Some(&i.key) == wanted.as_ref())
            .or_else(|| page.items.first())
        {
            page.selected.insert(page.section, item.key.clone());
        }
        cx.notify();
    }

    fn settings_section(&mut self, section: Section, w: &mut Window, cx: &mut Context<Self>) {
        if self.editing_settings() {
            return;
        }
        let page = &mut self.settings_page;
        page.reset_detail();
        page.section = section;
        w.focus(&page.focus);
        self.reload_settings(None, cx)
    }

    pub(super) fn editing_settings(&self) -> bool {
        self.editing || self.settings_page.draft.is_some()
    }

    pub(super) fn close_settings(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.request_exit(Exit::Tabs, w, cx)
    }

    pub(super) fn settings_back(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.request_exit(Exit::Back, w, cx)
    }

    pub(super) fn open_header_chat(
        &mut self,
        index: usize,
        beside: bool,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_page.open {
            self.searching = false;
            self.request_exit(Exit::Chat { index, beside }, w, cx)
        } else {
            self.open_page(index.into(), beside, w, cx)
        }
    }

    fn request_exit(&mut self, exit: Exit, w: &mut Window, cx: &mut Context<Self>) {
        let page = &mut self.settings_page;
        let dirty = if self.editing {
            self.editor.as_ref().is_some_and(|e| e.dirty(cx))
        } else {
            page.draft.as_ref().is_some_and(|d| d.dirty(cx))
        };
        if dirty {
            page.discard = Some(exit);
            w.focus(&page.focus);
            cx.notify();
        } else {
            self.leave_settings(exit, w, cx)
        }
    }

    fn leave_settings(&mut self, exit: Exit, w: &mut Window, cx: &mut Context<Self>) {
        let editing = self.editing_settings();
        let page = &mut self.settings_page;
        let close =
            !matches!(exit, Exit::Back) || (!editing && page.provider.is_none() && !page.expanded);
        if editing {
            if self.editing {
                self.editor = None;
                self.editing = false;
            }
            page.draft = None;
            page.discard = None;
            page.error = None;
        }
        if close || !editing {
            page.reset_detail();
        }
        if close {
            page.open = false;
            if let Exit::Chat { index, beside } = exit {
                self.open_page(index.into(), beside, w, cx)
            } else {
                self.focus_input(w, cx);
            }
        } else {
            w.focus(&page.focus);
        }
        cx.notify();
    }

    fn settings_nav(&self, cx: &mut Context<Self>) -> Div {
        let current = self.settings_page.section;
        let mut nav = stack().gap_1();
        for (i, section) in Section::ALL.into_iter().enumerate() {
            if i == 0 || i == 2 {
                nav = nav.child(
                    label(if i == 0 { "General" } else { "Configuration" }, MUTED)
                        .px_2()
                        .pt_3()
                        .pb_1(),
                );
            }
            let selected = section == current;
            nav = nav.child(
                row()
                    .id(("settings-section", i))
                    .debug_selector(|| section.title().to_string())
                    .gap_3()
                    .px_2()
                    .py_2()
                    .rounded_md()
                    .cursor_pointer()
                    .when(selected, |el| {
                        el.bg(rgb(HOVER)).font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(!selected, |el| el.hover(|s| s.bg(rgb(PANEL))))
                    .on_click(
                        cx.listener(move |this, _, w, cx| this.settings_section(section, w, cx)),
                    )
                    .child(icon(symbol(section), 16.).text_color(rgb(if selected {
                        TEXT
                    } else {
                        MUTED
                    })))
                    .child(section.title()),
            );
        }
        let path = self.home.directory.display().to_string();
        stack()
            .w(px(186.))
            .h_full()
            .flex_none()
            .bg(rgb(SIDEBAR))
            .p_3()
            .border_r_1()
            .border_color(rgb(LINE))
            .child(
                div()
                    .id("settings-nav")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(nav),
            )
            .child(
                stack()
                    .border_t_1()
                    .border_color(rgb(LINE))
                    .pt_3()
                    .gap_1()
                    .child(
                        row()
                            .gap_2()
                            .child(icon(IconName::FolderOpen, 15.))
                            .child("Application"),
                    )
                    .child(label(path, MUTED).truncate()),
            )
    }
}

fn heading(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(19.))
        .line_height(px(26.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(text.into())
}
fn note(text: impl Into<SharedString>) -> Div {
    div()
        .text_color(rgb(MUTED))
        .text_size(px(13.))
        .line_height(px(20.))
        .child(text.into())
}
fn rule() -> Div {
    div().w_full().h(px(1.)).flex_none().bg(rgb(LINE))
}
fn scroll(id: impl Into<ElementId>, child: impl IntoElement) -> Stateful<Div> {
    div()
        .id(id)
        .overflow_y_scroll()
        .min_h_0()
        .flex_1()
        .w_full()
        .child(child)
}

impl Desktop {
    pub(super) fn render_settings(&self, w: &mut Window, cx: &mut Context<Self>) -> Div {
        let page = &self.settings_page;
        let width = w.viewport_size().width;
        let editing = self.editing_settings();
        let panel = if let Some(editor) = self.editor.as_ref().filter(|_| self.editing) {
            self.editor_pane(editor, view::column_width(width), cx)
                .into_any_element()
        } else if let Some(d) = &page.draft {
            self.definition_editor(d, cx).into_any_element()
        } else {
            match page.section {
                Section::User | Section::Providers => {
                    let details = if page.section == Section::User {
                        self.user_settings(cx)
                    } else {
                        self.provider_settings(cx)
                    };
                    stack()
                        .size_full()
                        .child(self.settings_heading(cx))
                        .child(scroll(
                            page.provider.unwrap_or(page.section.title()),
                            details,
                        ))
                        .into_any_element()
                }
                _ => self
                    .collection(width >= px(SPLIT_WIDTH), w, cx)
                    .into_any_element(),
            }
        };
        let mut main = stack().flex_1().min_w_0().h_full().child(panel);
        if let Some(exit) = page.discard {
            main = main.child(
                row()
                    .gap_2()
                    .p_3()
                    .bg(rgb(PANEL))
                    .child(label("Discard unsaved changes?", TEXT).flex_1())
                    .child(
                        Button::new("settings-keep")
                            .small()
                            .label("Keep editing")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings_page.discard = None;
                                cx.notify()
                            })),
                    )
                    .child(
                        Button::new("settings-discard")
                            .debug_selector(|| "settings-discard".into())
                            .small()
                            .label("Discard")
                            .on_click(
                                cx.listener(move |this, _, w, cx| this.leave_settings(exit, w, cx)),
                            ),
                    ),
            );
        } else if let Some(text) = page.error.as_ref().or(page.message.as_ref()) {
            main = main.child(
                label(
                    text.clone(),
                    if page.error.is_some() {
                        0xffb5ae
                    } else {
                        0x8bdbbc
                    },
                )
                .px_4()
                .py_2()
                .bg(rgb(PANEL)),
            );
        }
        row()
            .flex_1()
            .w_full()
            .min_h_0()
            .track_focus(&page.focus)
            .on_action(cx.listener(|this, _: &super::CloseTab, w, cx| this.settings_back(w, cx)))
            .font_family(".SystemUIFont")
            .when(!editing && !page.nav_hidden, |el| {
                el.child(self.settings_nav(cx))
            })
            .child(main)
    }

    fn settings_heading(&self, cx: &mut Context<Self>) -> Div {
        let page = &self.settings_page;
        row()
            .px_5()
            .py_3()
            .gap_2()
            .border_b_1()
            .border_color(rgb(LINE))
            .child(heading(page.section.title()).flex_1())
            .child(
                Button::new("settings-reload")
                    .debug_selector(|| "settings-reload".into())
                    .small()
                    .ghost()
                    .icon(IconName::Redo2)
                    .tooltip(if page.provider.is_some() {
                        "Refresh provider"
                    } else {
                        "Reload from disk"
                    })
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.reload_settings(None, cx);
                        if let Some(id) = this.settings_page.provider {
                            this.load_provider(id, true, w, cx);
                        }
                    })),
            )
    }
}
