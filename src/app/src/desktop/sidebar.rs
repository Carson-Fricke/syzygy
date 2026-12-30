//! Workspace groups and the conversation trees displayed inside them.
use super::motion::{self, Button, Hover, HoverExt};
use super::{
    Desktop,
    view::{
        ACTIVE_CHAT, HOVER, MUTED, RUNNING_CHAT, SIDEBAR, TEXT, fading_label, icon, label, row,
        stack,
    },
    workflow,
};
use gpui::{prelude::*, *};
use gpui_component::{
    IconName, Sizable,
    button::ButtonVariants,
    menu::{DropdownMenu, PopupMenuItem},
    tooltip::Tooltip,
};
use std::sync::{Arc, LazyLock};
mod tree;
#[cfg(test)]
use runtime::engine::Kind;
pub(super) use tree::{Changes, Workspace, draft, known, load};
use tree::{rows_for, workspace};
#[cfg(test)]
use tree::{sync_children, visible};

static COMPOSE: LazyLock<Arc<Image>> = LazyLock::new(|| {
    Arc::new(Image::from_bytes(
        ImageFormat::Svg,
        include_bytes!("../../assets/compose.svg").to_vec(),
    ))
});

// Cheap row descriptions keep offscreen menus, icons and listeners out of layout.
pub(super) struct Rows {
    inputs: u64,
    rows: std::rc::Rc<Vec<SidebarRow>>,
}

enum SidebarRow {
    Workspace(usize),
    Chat(usize, usize),
    Phase {
        index: usize,
        depth: usize,
        name: String,
    },
    Attempt {
        index: usize,
        depth: usize,
        ordinal: usize,
        child: Option<usize>,
    },
    Archived,
}

const ROW_HEIGHT: Pixels = px(32.);

fn workflow_row(key: String, depth: usize, width: Pixels, selected: bool) -> motion::HoverDiv {
    let indent = (8. + 14. * depth as f32).min(f32::from(width - px(110.)).max(0.));
    row()
        .id(SharedString::from(key))
        .pl(px(indent))
        .w(width)
        .h(ROW_HEIGHT)
        .flex_none()
        .rounded_md()
        .cursor_pointer()
        .transition(move |el, t| el.bg(chat_background(selected, t)))
        .gap_1()
        .pr_2()
}

// Keep the grip clear of the native window resize border.
const COLLAPSED: Pixels = px(12.);
const MIN_WIDTH: Pixels = px(144.);
const CHAT_MIN_WIDTH: Pixels = px(420.);

pub(super) fn width(preferred: Option<Pixels>, viewport: Pixels) -> Pixels {
    let default = if viewport < px(840.) {
        px(190.)
    } else {
        px(238.)
    };
    preferred
        .unwrap_or(default)
        .min((viewport - CHAT_MIN_WIDTH).max(MIN_WIDTH))
}

pub(super) struct ResizeSidebar {
    offset: Pixels,
    threshold: Pixels,
    collapsed: bool,
}

impl ResizeSidebar {
    fn new(width: Pixels, pointer: Pixels) -> Self {
        let collapsed = width == COLLAPSED;
        Self {
            offset: pointer - width,
            threshold: if collapsed { px(24.) } else { px(80.) },
            collapsed,
        }
    }

    pub(super) fn width(&mut self, pointer: Pixels, viewport: Pixels) -> Pixels {
        let x = pointer - self.offset;
        // A slight reversal at the snap point shouldn't toggle the whole panel.
        if x < self.threshold - px(4.) {
            self.collapsed = true;
        } else if x > self.threshold + px(4.) {
            self.collapsed = false;
        }
        if self.collapsed {
            COLLAPSED
        } else {
            width(Some(x.max(MIN_WIDTH)), viewport)
        }
    }
}

fn chevron(open: bool) -> IconName {
    if open {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    }
}

fn title(text: String) -> Div {
    row().text_size(px(13.5)).line_height(px(20.)).child(text)
}

fn chat_background(active: bool, t: f32) -> Hsla {
    if active {
        motion::mix(rgb(0x302e3c), rgb(0x39364a), t)
    } else {
        Hsla::from(rgb(HOVER)).opacity(t)
    }
}

impl Desktop {
    fn add_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open workspace".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let selection = paths.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let path = match selection {
                    Ok(Ok(Some(paths))) => paths.into_iter().next(),
                    Ok(Err(error)) => {
                        this.chats[this.active].error = Some(error.to_string());
                        cx.notify();
                        return;
                    }
                    _ => None,
                };
                let Some(path) = path else { return };
                match path.canonicalize() {
                    Ok(path) => {
                        let group = workspace(&mut this.workspaces, &path);
                        this.new_in(group, window, cx);
                    }
                    Err(error) => {
                        this.chats[this.active].error = Some(error.to_string());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn workspace_header(
        &self,
        i: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let hover = Hover::read(("workspace-hover", i), window, cx);
        let group = &self.workspaces[i];
        let action_size = px(22.);
        let path = group.path.clone();
        let menu = Button::new(("workspace-menu", i))
            .ghost()
            .small()
            .size(action_size)
            .p_0()
            .tooltip("Workspace options")
            .icon(IconName::Ellipsis)
            .dropdown_menu_with_anchor(Corner::TopRight, move |menu, _, _| {
                let folder = path.clone();
                let display = path.to_string_lossy();
                let display = match display.strip_prefix(r"\\?\") {
                    Some(rest) => match rest.strip_prefix(r"UNC\") {
                        Some(share) => format!(r"\\{share}"),
                        None => rest.to_owned(),
                    },
                    None => display.into_owned(),
                };
                menu.item(
                    PopupMenuItem::new("Open folder")
                        .icon(IconName::FolderOpen)
                        .on_click(move |_, _, cx| cx.open_with_system(&folder)),
                )
                .item(
                    PopupMenuItem::new("Copy folder path")
                        .icon(IconName::Copy)
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(display.clone()))
                        }),
                )
            });
        row()
            .id(("workspace-row", i))
            .h(ROW_HEIGHT)
            .flex_none()
            .px(px(2.))
            .text_color(motion::mix(rgb(0xcacaca), rgb(TEXT), hover.amount))
            .child(
                row()
                    .id(("workspace", i))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .pl(px(3.))
                    .gap(px(4.))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let group = &mut this.workspaces[i];
                        group.collapsed = !group.collapsed;
                        cx.notify();
                    }))
                    .child(icon(
                        if group.collapsed {
                            IconName::FolderClosed
                        } else {
                            IconName::FolderOpen
                        },
                        17.,
                    ))
                    .child(
                        fading_label(title(group.name()), rgb(SIDEBAR).into(), px(0.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .debug_selector(|| format!("workspace-title-{i}")),
                    )
                    .child(
                        icon(chevron(!group.collapsed), 14.)
                            .flex_none()
                            .text_color(rgb(MUTED)),
                    ),
            )
            .child(
                row()
                    .relative()
                    .h_full()
                    .flex_none()
                    .w(action_size * 2. * hover.amount)
                    .child(
                        hover.reveal(row()).absolute().right_0().child(menu).child(
                            Button::new(("new-chat", i))
                                .ghost()
                                .small()
                                .size(action_size)
                                .w(action_size)
                                .p_0()
                                .tooltip("New chat")
                                .child(img(Arc::clone(&COMPOSE)).size(px(16.)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.new_in(i, window, cx)
                                })),
                        ),
                    ),
            )
            .on_hover(hover.listener())
    }

    fn child_toggle(&self, i: usize, cx: &mut Context<Self>) -> Button {
        let chat = &self.chats[i];
        Button::new(("children", i))
            .xsmall()
            .ghost()
            .icon(chevron(chat.expanded))
            .tooltip(if chat.expanded {
                "Hide children"
            } else {
                "Show children"
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                let chat = &mut this.chats[i];
                chat.expanded = !chat.expanded;
                cx.notify()
            }))
    }

    fn chat_row(
        &self,
        i: usize,
        depth: usize,
        width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let hover = Hover::read(("chat-hover", i), window, cx);
        let chat = &self.chats[i];
        let active = self.active == i && self.tabs[&self.focused].page.phase.is_none();
        let has_children = !chat.children.is_empty()
            || chat
                .workflow
                .as_ref()
                .is_some_and(|wf| !wf.phases().is_empty());
        let background = chat_background(active, hover.amount);
        let mut line = row()
            .id(("chat", i))
            .w(width)
            .min_w_0()
            .h(ROW_HEIGHT)
            .flex_none()
            .rounded_md()
            .pr_2()
            .gap_1()
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, w, cx| {
                this.open_page(i.into(), w.modifiers().shift, w, cx)
            }))
            .bg(background);
        for _ in 0..depth
            .min(5)
            .min((f32::from(width - px(112.)) / 20.) as usize)
        {
            line = line.child(
                div()
                    .flex_none()
                    .ml(px(10.))
                    .w(px(6.))
                    .h_full()
                    .border_l_1()
                    .border_color(rgb(0x38393e)),
            )
        }
        if has_children {
            line = line.child(self.child_toggle(i, cx));
        } else {
            line = line.child(div().w(px(22.)).flex_none())
        }
        // Split the menu slot between the visible title and the space outside
        // its clip. The total width, menu anchor and status dot stay fixed.
        let show_menu = chat.can_rename();
        let slot = if show_menu { px(24.) } else { px(0.) };
        let reserved = if active { slot } else { slot * hover.amount };
        let mut content = row()
            .relative()
            .flex_initial()
            .min_w(slot)
            .pr(reserved)
            .child(
                fading_label(
                    title(chat.title.clone()),
                    Hsla::from(rgb(SIDEBAR)).blend(background),
                    slot - reserved,
                )
                .text_color(rgb(if active { TEXT } else { 0xcacacf }))
                .debug_selector(|| format!("chat-title-{i}")),
            );
        if show_menu {
            let desktop = cx.weak_entity();
            let archive = if chat.archived { "Restore" } else { "Archive" };
            let disabled = !chat.can_archive_or_delete();
            let menu = Button::new(("chat-menu", i))
                .ghost()
                .xsmall()
                .icon(IconName::Ellipsis)
                .tooltip("Chat options")
                .dropdown_menu_with_anchor(Corner::TopRight, move |menu, _, _| {
                    let (rename, toggle, delete) =
                        (desktop.clone(), desktop.clone(), desktop.clone());
                    menu.item(PopupMenuItem::new("Rename…").on_click(move |_, w, cx| {
                        let _ = rename.update(cx, |this, cx| this.prompt_rename(i, w, cx));
                    }))
                    .item(PopupMenuItem::new(archive).disabled(disabled).on_click(
                        move |_, w, cx| {
                            let _ = toggle.update(cx, |this, cx| this.archive_chat(i, w, cx));
                        },
                    ))
                    .separator()
                    .item(
                        PopupMenuItem::new("Delete…").disabled(disabled).on_click(
                            move |_, w, cx| {
                                let _ = delete.update(cx, |this, cx| this.confirm_delete(i, w, cx));
                            },
                        ),
                    )
                });
            content = content.child(
                row()
                    .absolute()
                    .right_0()
                    .when(!active, |el| hover.reveal(el))
                    .child(
                        row()
                            .id(("chat-actions", i))
                            .flex_none()
                            .debug_selector(|| format!("chat-menu-{i}"))
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .child(menu),
                    ),
            );
        }
        line.child(chat.symbol(active, false))
            .child(content.ml_1())
            .when(chat.archived && width >= px(230.), |e| {
                e.child(label("Archived", MUTED).flex_none())
            })
            .when(chat.busy || self.showing(i), |e| {
                e.child(
                    div()
                        .flex_none()
                        .size(px(6.))
                        .rounded_full()
                        .bg(rgb(if chat.busy { RUNNING_CHAT } else { ACTIVE_CHAT })),
                )
            })
            .on_hover(hover.listener())
    }

    fn sidebar_row(
        &self,
        entry: &SidebarRow,
        width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match entry {
            SidebarRow::Workspace(i) => self
                .workspace_header(*i, window, cx)
                .w(width)
                .into_any_element(),
            SidebarRow::Chat(index, depth) => self
                .chat_row(*index, *depth, width, window, cx)
                .into_any_element(),
            SidebarRow::Phase { index, depth, name } => {
                let index = *index;
                let Some(g) = self.chats[index]
                    .workflow
                    .as_ref()
                    .and_then(|wf| wf.graph.as_ref())
                else {
                    return div().into_any_element();
                };
                let state = workflow::phase_status(g, name);
                let title = workflow::phase_name(g, name);
                let tip = format!("{title} · {}", state.text);
                let name = name.clone();
                let tab = &self.tabs[&self.focused];
                let selected = tab.page.index == index
                    && tab.page.phase.is_none()
                    && tab.graph.inspecting(&name);
                workflow_row(format!("phase-{index}-{name}"), *depth, width, selected)
                    .debug_selector(|| format!("sidebar-phase-{index}-{name}"))
                    .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                    .child(
                        icon(state.glyph, 14.)
                            .text_color(rgb(state.tone))
                            .flex_none(),
                    )
                    .child(
                        label(title, if state.tone == MUTED { MUTED } else { TEXT })
                            .flex_1()
                            .min_w_0()
                            .truncate(),
                    )
                    .when(width >= px(205.), |r| {
                        r.child(
                            label(state.text, state.tone)
                                .ml_1()
                                .text_size(px(10.))
                                .flex_none(),
                        )
                    })
                    .on_click(
                        cx.listener(move |this, _, w, cx| this.show_phase(index, &name, w, cx)),
                    )
                    .into_any_element()
            }
            SidebarRow::Attempt {
                index,
                depth,
                ordinal,
                child,
            } => {
                let index = *index;
                let Some(g) = self.chats[index]
                    .workflow
                    .as_ref()
                    .and_then(|wf| wf.graph.as_ref())
                else {
                    return div().into_any_element();
                };
                let a = &g.attempts[*ordinal];
                let page = workflow::attempt_page(index, a);
                let selected = self.tabs[&self.focused].page == page || *child == Some(self.active);
                let role = g
                    .structure
                    .as_ref()
                    .and_then(|s| s.actors.get(&a.phase))
                    .map(String::as_str)
                    .unwrap_or(if a.agent.is_some() { "Agent" } else { "Result" });
                let tone = if selected {
                    ACTIVE_CHAT
                } else if a.completed.is_some() {
                    MUTED
                } else {
                    workflow::phase_status(g, &a.phase).tone
                };
                let branch = child.filter(|&i| !self.chats[i].children.is_empty());
                workflow_row(
                    format!("attempt-{index}-{ordinal}"),
                    *depth,
                    width,
                    selected,
                )
                .debug_selector(|| format!("sidebar-attempt-{index}-{}-{}", a.phase, a.attempt))
                .child(
                    div()
                        .w(px(1.))
                        .h_full()
                        .flex_none()
                        .bg(rgb(0x414147))
                        .mr_1(),
                )
                .when_some(branch, |r, i| r.child(self.child_toggle(i, cx)))
                .child(
                    icon(
                        if a.agent.is_some() {
                            IconName::Bot
                        } else {
                            IconName::BookOpen
                        },
                        14.,
                    )
                    .text_color(rgb(tone))
                    .flex_none(),
                )
                .child(
                    label(role.to_owned(), if selected { TEXT } else { 0xc7c7ce })
                        .flex_1()
                        .min_w_0()
                        .truncate(),
                )
                .child(
                    label(workflow::attempt_label(a.attempt), tone)
                        .flex_none()
                        .text_size(px(11.)),
                )
                .on_click(cx.listener(move |this, _, w, cx| {
                    this.open_page(page.clone(), w.modifiers().shift, w, cx)
                }))
                .into_any_element()
            }
            SidebarRow::Archived => row()
                .h(ROW_HEIGHT)
                .child(
                    Button::new("show-archived")
                        .ghost()
                        .small()
                        .label(if self.show_archived {
                            "Hide archived"
                        } else {
                            "Show archived"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_archived = !this.show_archived;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        }
    }

    /// Everything `build_rows` reads. Comparing it each frame means nothing
    /// that changes a chat has to remember the sidebar.
    fn sidebar_inputs(&self) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        self.show_archived.hash(&mut hash);
        self.workspaces.len().hash(&mut hash);
        for group in &self.workspaces {
            group.collapsed.hash(&mut hash);
        }
        for chat in &self.chats {
            (chat.workspace, chat.parent, &chat.children).hash(&mut hash);
            (chat.removed, chat.archived, chat.expanded).hash(&mut hash);
            if chat.expanded
                && let Some(workflow) = &chat.workflow
            {
                workflow.cursor().hash(&mut hash);
            }
        }
        hash.finish()
    }

    fn build_rows(&self) -> Vec<SidebarRow> {
        let mut rows = Vec::new();
        let mut roots = vec![vec![]; self.workspaces.len()];
        tree::group_roots(&self.chats, &mut roots);
        for (i, (group, children)) in self.workspaces.iter().zip(roots).enumerate() {
            rows.push(SidebarRow::Workspace(i));
            rows.extend(rows_for(&self.chats, children, group, self.show_archived));
        }
        if self.chats.iter().any(|c| c.archived && !c.removed) {
            rows.push(SidebarRow::Archived);
        }
        rows
    }

    pub(super) fn sidebar(&mut self, width: Pixels, cx: &mut Context<Self>) -> Div {
        if width == COLLAPSED {
            return div().w(width).h_full().flex_none().bg(rgb(SIDEBAR));
        }
        let inputs = self.sidebar_inputs();
        let rows = match &self.sidebar_rows {
            Some(built) if built.inputs == inputs => built.rows.clone(),
            _ => {
                let rows = std::rc::Rc::new(self.build_rows());
                self.sidebar_rows = Some(Rows {
                    inputs,
                    rows: rows.clone(),
                });
                rows
            }
        };
        // Uniform list measures the first row to size all items. Constrain both
        // headers and chats so a long workspace name cannot widen the list.
        let row_width = (width - px(17.)).max(px(0.));
        let list = uniform_list(
            "chat-list",
            rows.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                rows[range]
                    .iter()
                    .map(|entry| this.sidebar_row(entry, row_width, window, cx))
                    .collect()
            }),
        )
        .w_full()
        .flex_1()
        .min_h_0();
        stack()
            .w(width)
            .font_family(".SystemUIFont")
            .h_full()
            .flex_none()
            .bg(rgb(SIDEBAR))
            .text_color(rgb(TEXT))
            .px(px(8.))
            .py(px(9.))
            .border_r_1()
            .border_color(rgb(0x343538))
            .child(
                row()
                    .h(px(29.))
                    .px_2()
                    .justify_between()
                    .child(
                        label("WORKSPACES", MUTED)
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        Button::new("new-chat-here")
                            .xsmall()
                            .ghost()
                            .tooltip("New chat in the focused workspace")
                            .child(img(Arc::clone(&COMPOSE)).size(px(15.)))
                            .on_click(
                                cx.listener(|this, _, w, cx| this.new_chat(&super::NewChat, w, cx)),
                            ),
                    ),
            )
            .child(list)
            .children(crate::chats::unreadable(self.unreadable).map(|note| {
                div()
                    .px_2()
                    .py_1()
                    .text_size(px(12.))
                    .line_height(px(17.))
                    .text_color(rgb(MUTED))
                    .child(note)
            }))
            .child(
                row()
                    .id("open-workspace")
                    .px_2()
                    .py_1()
                    .mt_1()
                    .gap_2()
                    .border_t_1()
                    .border_color(rgb(HOVER))
                    .cursor_pointer()
                    .transition(|el, t| el.text_color(motion::mix(rgb(MUTED), rgb(TEXT), t)))
                    .on_click(cx.listener(|this, _, window, cx| this.add_workspace(window, cx)))
                    .child(icon(IconName::Plus, 16.))
                    .child(div().text_size(px(14.)).child("Open workspace")),
            )
            .child(
                row()
                    .id("open-settings")
                    .debug_selector(|| "open-settings".into())
                    .px_2()
                    .py_1()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|el| el.bg(rgb(HOVER)))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_settings(&super::OpenSettings, window, cx)
                    }))
                    .child(icon(IconName::Settings2, 16.))
                    .child(div().text_size(px(14.)).child("Settings")),
            )
    }

    pub(super) fn divider(&self, width: Pixels, cx: &mut Context<Self>) -> impl IntoElement {
        let collapsed = width == COLLAPSED;
        let left = width - px(5.);
        div()
            .id("sidebar-divider")
            .absolute()
            .top_0()
            .bottom_0()
            .left(left)
            .w(px(10.))
            .occlude()
            .cursor_col_resize()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    this.begin_resize(
                        super::workspace::Divider::Sidebar(ResizeSidebar::new(
                            width,
                            event.position.x,
                        )),
                        cx,
                    );
                }),
            )
            .transition(move |el, t| {
                el.child(
                    div()
                        .absolute()
                        .left_0()
                        .w(px(10.))
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().h_full().w(px(1. + t)).bg(motion::mix(
                            rgb(0x303030),
                            rgb(0x887bff),
                            t,
                        )))
                        .when(collapsed, |el| {
                            el.child(
                                div()
                                    .absolute()
                                    .w(px(3.))
                                    .h(px(40.))
                                    .rounded_full()
                                    .bg(motion::mix(rgb(MUTED), rgb(0x887bff), t)),
                            )
                        }),
                )
            })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/sidebar.rs"]
mod tests;
