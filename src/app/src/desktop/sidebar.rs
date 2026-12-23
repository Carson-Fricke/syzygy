//! Workspace groups and the conversation trees displayed inside them.
use super::{
    Desktop,
    view::{HOVER, MUTED, SIDEBAR, TEXT, icon, row, stack},
};
use gpui::{prelude::*, *};
use gpui_component::{
    IconName, Sizable,
    button::{Button, ButtonVariants},
    menu::{DropdownMenu, PopupMenuItem},
};
use std::sync::{Arc, LazyLock};
mod tree;
#[cfg(test)]
use runtime::engine::Kind;
#[cfg(test)]
use tree::visible;
pub(super) use tree::{Workspace, draft, load, sync_children};
use tree::{rows_for, workspace};

static COMPOSE: LazyLock<Arc<Image>> = LazyLock::new(|| {
    Arc::new(Image::from_bytes(
        ImageFormat::Svg,
        include_bytes!("../../assets/compose.svg").to_vec(),
    ))
});

// Keep the grip clear of the native window resize border.
const COLLAPSED: Pixels = px(12.);
const MIN_WIDTH: Pixels = px(144.);
const CHAT_MIN_WIDTH: Pixels = px(420.);

pub(super) fn width(preferred: Option<Pixels>, viewport: Pixels) -> Pixels {
    let default = if viewport < px(840.) {
        px(190.)
    } else {
        px(280.)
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

    fn width(&mut self, pointer: Pixels, viewport: Pixels) -> Pixels {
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

fn sidebar_name(text: String) -> Div {
    // Keep the chevron next to short names and let long names shrink before it.
    div()
        .flex_initial()
        .min_w_0()
        .text_size(px(15.))
        .line_height(px(20.))
        .line_clamp(1)
        .text_ellipsis()
        .child(text)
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

    fn workspace_header(&self, i: usize, cx: &mut Context<Self>) -> Div {
        let group = &self.workspaces[i];
        let path = group.path.clone();
        let menu = Button::new(("workspace-menu", i))
            .ghost()
            .small()
            .size(px(22.))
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
            .group("workspace")
            .h(px(26.))
            .flex_none()
            .px(px(2.))
            .text_color(rgb(0xcacaca))
            .child(
                row()
                    .id(("workspace", i))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .pl(px(3.))
                    .gap(px(4.))
                    .cursor_pointer()
                    .hover(|el| el.text_color(rgb(TEXT)))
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
                    .child(sidebar_name(group.name()))
                    .child(
                        icon(chevron(!group.collapsed), 14.)
                            .flex_none()
                            .text_color(rgb(MUTED)),
                    ),
            )
            .child(
                row()
                    .invisible()
                    .group_hover("workspace", |el| el.visible())
                    .child(menu)
                    .child(
                        Button::new(("new-chat", i))
                            .ghost()
                            .small()
                            .size(px(22.))
                            .p_0()
                            .tooltip("New chat")
                            .child(img(Arc::clone(&COMPOSE)).size(px(16.)))
                            .on_click(
                                cx.listener(move |this, _, window, cx| this.new_in(i, window, cx)),
                            ),
                    ),
            )
    }

    fn chat_row(&self, i: usize, depth: usize, cx: &mut Context<Self>) -> Stateful<Div> {
        let chat = &self.chats[i];
        let active = self.active == i;
        row()
            .id(("chat", i))
            .h(px(24.))
            .flex_none()
            .rounded_md()
            .pl(px(26. + depth.min(4) as f32 * 16.))
            .pr_1()
            .gap_1()
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| this.select(i, window, cx)))
            .when(active, |el| el.bg(rgb(0x2e2f30)))
            .hover(|el| el.bg(rgb(if active { 0x2e2f30 } else { HOVER })))
            .when(chat.archived, |el| {
                el.child(super::view::label("Archived", MUTED))
            })
            .when(chat.fork_at.is_some(), |el| {
                el.child(super::view::label("↳", MUTED))
            })
            .when(chat.busy || chat.agent, |el| {
                let symbol = if !chat.approvals.is_empty() {
                    IconName::Bell
                } else if chat.busy {
                    IconName::LoaderCircle
                } else {
                    IconName::Bot
                };
                el.child(icon(symbol, 14.).flex_none().text_color(rgb(MUTED)))
            })
            .child(sidebar_name(chat.title.clone()).text_color(rgb(if active {
                TEXT
            } else {
                0xcacaca
            })))
            .when(!chat.children.is_empty(), |el| {
                el.child(
                    Button::new(("children", i))
                        .xsmall()
                        .ghost()
                        .child(icon(chevron(chat.expanded), 14.).text_color(rgb(MUTED)))
                        .size(px(20.))
                        .p_0()
                        .tooltip(if chat.expanded {
                            "Hide children"
                        } else {
                            "Show children"
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            let chat = &mut this.chats[i];
                            chat.expanded = !chat.expanded;
                            cx.notify();
                        })),
                )
            })
    }

    pub(super) fn sidebar(&self, width: Pixels, cx: &mut Context<Self>) -> Div {
        if width == COLLAPSED {
            return div().w(width).h_full().flex_none().bg(rgb(SIDEBAR));
        }
        let mut list = stack()
            .id("chat-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        for (i, group) in self.workspaces.iter().enumerate() {
            if i != 0 {
                list = list.child(div().h(px(4.)).flex_none());
            }
            list = list.child(self.workspace_header(i, cx));
            for (index, depth) in rows_for(&self.chats, i, group, self.show_archived) {
                list = list.child(self.chat_row(index, depth, cx));
            }
        }
        if self.chats.iter().any(|c| c.archived && !c.removed) {
            list = list.child(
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
            );
        }
        stack()
            .w(width)
            .font_family(".SystemUIFont")
            .h_full()
            .flex_none()
            .bg(rgb(SIDEBAR))
            .text_color(rgb(TEXT))
            .px(px(3.))
            .py(px(3.))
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
                    .text_color(rgb(MUTED))
                    .hover(|el| el.text_color(rgb(TEXT)))
                    .on_click(cx.listener(|this, _, window, cx| this.add_workspace(window, cx)))
                    .child(icon(IconName::Plus, 16.))
                    .child(div().text_size(px(14.)).child("Open workspace")),
            )
    }

    fn resize_sidebar(&mut self, x: Pixels, window: &Window, cx: &mut Context<Self>) {
        let Some(drag) = &mut self.sidebar_drag else {
            return;
        };
        let width = drag.width(x, window.viewport_size().width);
        if self.sidebar_width != Some(width) {
            // Follow the last line as it wraps, unless the reader scrolled up.
            if (self.scroll.offset().y + self.scroll.max_offset().height).abs() <= px(1.) {
                self.scroll.scroll_to_bottom();
            }
            self.sidebar_width = Some(width);
            cx.notify();
        }
    }

    fn end_resize(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar_drag.is_some() {
            self.resize_sidebar(event.position.x, window, cx);
            self.finish_resize(cx);
        }
    }

    fn finish_resize(&mut self, cx: &mut Context<Self>) {
        self.sidebar_drag = None;
        cx.notify();
    }

    pub(super) fn divider(&self, width: Pixels, cx: &mut Context<Self>) -> impl IntoElement {
        let collapsed = width == COLLAPSED;
        let dragging = self.sidebar_drag.is_some();
        let left = width - px(5.);
        div()
            .id("sidebar-divider")
            .absolute()
            .top_0()
            .bottom_0()
            // Capture the whole row while resizing so neither the cursor nor
            // hover controls flicker as the pointer outruns the divider.
            .when(!dragging, |el| el.left(left).w(px(10.)))
            .when(dragging, |el| el.left_0().right_0())
            .occlude()
            .cursor_col_resize()
            .group("divider")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    this.sidebar_drag = Some(ResizeSidebar::new(width, event.position.x));
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                if event.dragging() {
                    this.resize_sidebar(event.position.x, window, cx);
                } else if this.sidebar_drag.is_some() {
                    this.finish_resize(cx);
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::end_resize))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::end_resize))
            .child(
                div()
                    .absolute()
                    .left(if dragging { left } else { px(0.) })
                    .w(px(10.))
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .h_full()
                            .w(px(1.))
                            .bg(rgb(0x303030))
                            .group_hover("divider", |el| el.w(px(2.)).bg(rgb(0x887bff))),
                    )
                    .when(collapsed, |el| {
                        el.child(
                            div()
                                .absolute()
                                .w(px(3.))
                                .h(px(40.))
                                .rounded_full()
                                .bg(rgb(MUTED))
                                .group_hover("divider", |grip| grip.bg(rgb(0x887bff))),
                        )
                    }),
            )
    }
}

#[cfg(test)]
#[path = "../../tests/unit/sidebar.rs"]
mod tests;
