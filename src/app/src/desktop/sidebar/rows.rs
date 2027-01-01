//! Build controls and interactions for the visible workspace, chat and workflow rows.
use super::super::{
    motion::Hover,
    view::{ACTIVE_CHAT, RUNNING_CHAT, UNREAD_CHAT, fading_label},
    workflow,
    workspace::Dragged,
};
use super::*;
use gpui_component::{
    menu::{DropdownMenu, PopupMenuItem},
    tooltip::Tooltip,
};

const ROW_HEIGHT: Pixels = px(32.);
// Titles line up whatever a row shows in these columns.
const CHEVRON_WIDTH: Pixels = px(22.);
const SYMBOL_WIDTH: Pixels = px(16.);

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

/// A chat on its way to another place in its workspace.
struct Moving {
    chat: usize,
    workspace: usize,
    place: tree::Place,
    title: String,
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
                let copy = path.clone();
                menu.item(
                    PopupMenuItem::new("Open folder")
                        .icon(IconName::FolderOpen)
                        .on_click(move |_, _, cx| cx.open_with_system(&folder)),
                )
                .item(
                    PopupMenuItem::new("Copy folder path")
                        .icon(IconName::Copy)
                        .on_click(move |_, _, cx| {
                            let path = runtime::workspace::plain(&copy);
                            cx.write_to_clipboard(ClipboardItem::new_string(
                                path.to_string_lossy().into_owned(),
                            ))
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
        if chat.parent.is_none() {
            let workspace = chat.workspace;
            let place = tree::placement(&self.chats, i);
            let moving = Moving {
                chat: i,
                workspace,
                place,
                title: chat.title.clone(),
            };
            line = line
                .on_drag(moving, |moving, _, _, cx| {
                    cx.stop_propagation();
                    cx.new(|_| Dragged(moving.title.clone()))
                })
                .can_drop(move |dragged, _, _| {
                    dragged
                        .downcast_ref::<Moving>()
                        .is_some_and(|moving| moving.chat != i && moving.workspace == workspace)
                })
                // Mark the edge where the chat will land.
                .drag_over::<Moving>(move |style, moving, _, _| {
                    let style = style.border_color(rgb(ACTIVE_CHAT));
                    if moving.place < place {
                        style.border_b_2()
                    } else {
                        style.border_t_2()
                    }
                })
                .on_drop(cx.listener(move |this, moving: &Moving, _, cx| {
                    this.place_chat(moving.chat, i, cx)
                }));
        }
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
        line = line.child(
            row()
                .debug_selector(|| format!("chat-children-{i}"))
                .w(CHEVRON_WIDTH)
                .flex_none()
                .justify_center()
                .when(has_children, |el| el.child(self.child_toggle(i, cx))),
        );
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
            let unread = chat.unread;
            let mark = if unread {
                "Mark as read"
            } else {
                "Mark as unread"
            };
            let disabled = !chat.can_archive_or_delete();
            let menu = Button::new(("chat-menu", i))
                .ghost()
                .xsmall()
                .icon(IconName::Ellipsis)
                .tooltip("Chat options")
                .dropdown_menu_with_anchor(Corner::TopRight, move |menu, _, _| {
                    let (rename, toggle, delete) =
                        (desktop.clone(), desktop.clone(), desktop.clone());
                    let read = desktop.clone();
                    menu.item(PopupMenuItem::new("Rename…").on_click(move |_, w, cx| {
                        let _ = rename.update(cx, |this, cx| this.prompt_rename(i, w, cx));
                    }))
                    .item(PopupMenuItem::new(mark).on_click(move |_, _, cx| {
                        let _ = read.update(cx, |this, cx| {
                            this.set_unread(i, !unread);
                            cx.notify()
                        });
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
        let symbol = row()
            .w(SYMBOL_WIDTH)
            .flex_none()
            .justify_center()
            .child(chat.symbol(active, false));
        // The icon already turns green for a running chat.
        let tone = if chat.unread {
            Some(UNREAD_CHAT)
        } else if chat.busy {
            Some(RUNNING_CHAT)
        } else {
            self.showing(i).then_some(ACTIVE_CHAT)
        };
        line.child(symbol)
            .child(content.ml_1())
            .when(chat.archived && width >= px(230.), |e| {
                e.child(label("Archived", MUTED).flex_none())
            })
            .when_some(tone, |e, tone| {
                e.child(
                    div()
                        .when(chat.unread, |dot| {
                            dot.debug_selector(|| format!("chat-unread-{i}"))
                        })
                        .flex_none()
                        .size(px(6.))
                        .rounded_full()
                        .bg(rgb(tone)),
                )
            })
            .on_hover(hover.listener())
    }

    pub(super) fn sidebar_row(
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
}
