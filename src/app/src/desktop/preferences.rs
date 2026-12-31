//! One window-wide settings surface. The workspace layout and its drafts stay mounted.
use super::{
    Desktop, Listing, OpenSettings,
    motion::Button,
    panel::field,
    providers,
    view::{
        self, HEADER_HEIGHT, HOVER, LINE, MUTED, PANEL, SIDEBAR, SURFACE, TEXT, icon, label, row,
        stack,
    },
};
use crate::catalog::{
    hooks::HookEvent,
    library::{Item, Section},
    preferences::Preferences,
};
use gpui::{prelude::*, *};
use gpui_component::{
    Disableable, IconName, Root, Selectable, Sizable, TitleBar,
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

pub(super) struct Page {
    pub open: bool,
    focus: FocusHandle,
    section: Section,
    selected: BTreeMap<Section, String>,
    items: Vec<Item>,
    expanded: bool,
    prefs: Preferences,
    draft: Option<Draft>,
    discard: bool,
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
        self.discard = false;
        w.focus(&self.focus);
    }

    pub fn new(cx: &mut App) -> Self {
        Self {
            open: false,
            focus: cx.focus_handle(),
            section: Section::User,
            selected: BTreeMap::new(),
            items: vec![],
            expanded: false,
            prefs: Preferences::default(),
            draft: None,
            discard: false,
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
        if self.editing || self.settings_page.draft.is_some() {
            return;
        }
        let page = &mut self.settings_page;
        page.expanded = false;
        page.provider = None;
        page.details = None;
        page.key = None;
        page.section = section;
        w.focus(&page.focus);
        self.reload_settings(None, cx)
    }

    pub(super) fn settings_back(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let page = &mut self.settings_page;
        if self.editing || page.draft.is_some() {
            let dirty = if self.editing {
                self.editor.as_ref().is_some_and(|e| e.dirty(cx))
            } else {
                page.draft.as_ref().is_some_and(|d| d.dirty(cx))
            };
            if dirty && !page.discard {
                page.discard = true;
                cx.notify();
                return;
            }
            if self.editing {
                self.editor = None;
                self.editing = false;
            }
            page.draft = None;
            page.discard = false;
            page.error = None;
        } else if page.provider.is_some() {
            page.provider = None;
            page.details = None;
            page.key = None;
            page.message = None;
            page.error = None;
        } else if page.expanded {
            page.expanded = false;
        } else {
            page.open = false;
            self.focus_input(w, cx);
            cx.notify();
            return;
        }
        w.focus(&page.focus);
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
        let editing = self.editing || page.draft.is_some();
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
                        .child(
                            heading(page.section.title())
                                .px_5()
                                .py_3()
                                .border_b_1()
                                .border_color(rgb(LINE)),
                        )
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
        // Only buttons should intercept title-bar presses. Leave the heading
        // and remaining width in the native drag region on every page.
        let control = |button: Button| {
            row()
                .flex_none()
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(button)
        };
        let title = TitleBar::new().bg(rgb(SIDEBAR)).h(HEADER_HEIGHT).child(
            row()
                .flex_1()
                .h_full()
                .gap_3()
                .child(control(
                    Button::new("settings-back")
                        .ghost()
                        .small()
                        .icon(IconName::ArrowLeft)
                        .tooltip("Back · Esc")
                        .on_click(cx.listener(|this, _, w, cx| this.settings_back(w, cx))),
                ))
                .child(icon(IconName::Settings, 16.))
                .child(label("Settings", TEXT).text_size(px(15.)))
                .when(!editing, |el| {
                    el.child(control(
                        Button::new("settings-reload")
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
                    ))
                })
                .child(
                    div()
                        .debug_selector(|| "settings-drag".into())
                        .flex_1()
                        .h_full()
                        .window_control_area(WindowControlArea::Drag),
                ),
        );
        let mut main = stack().flex_1().min_w_0().h_full().child(panel);
        if page.discard {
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
                                this.settings_page.discard = false;
                                cx.notify()
                            })),
                    )
                    .child(
                        Button::new("settings-discard")
                            .small()
                            .label("Discard")
                            .on_click(cx.listener(|this, _, w, cx| this.settings_back(w, cx))),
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
        stack()
            .size_full()
            .debug_selector(|| "settings-window".into())
            .key_context("Syzygy")
            .track_focus(&page.focus)
            .on_action(cx.listener(|this, _: &super::Dismiss, w, cx| this.settings_back(w, cx)))
            .on_action(cx.listener(|this, _: &super::CloseTab, w, cx| this.settings_back(w, cx)))
            .font_family(".SystemUIFont")
            .text_size(px(14.))
            .line_height(px(21.))
            .bg(rgb(SURFACE))
            .text_color(rgb(TEXT))
            .child(title)
            .child(
                row()
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .when(!editing, |el| el.child(self.settings_nav(cx)))
                    .child(main),
            )
            .children(Root::render_dialog_layer(w, cx))
    }
}
