//! Workspace groups and the conversation trees displayed inside them.
use super::motion::{self, Button, HoverExt};
use super::{
    Desktop,
    view::{HOVER, MUTED, SIDEBAR, TEXT, icon, label, row, stack},
};
use gpui::{prelude::*, *};
use gpui_component::{IconName, Sizable, button::ButtonVariants};
use std::sync::{Arc, LazyLock};
mod resize;
mod rows;
mod tree;
use resize::COLLAPSED;
pub(super) use resize::{ResizeSidebar, width};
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

    /// The operator dropped one chat on another in the same workspace.
    fn place_chat(&mut self, moved: usize, target: usize, cx: &mut Context<Self>) {
        if tree::place(&mut self.chats, moved, target) {
            self.save_layout();
            cx.notify();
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
            (chat.removed, chat.archived, chat.expanded, chat.rank).hash(&mut hash);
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
    }
}

#[cfg(test)]
#[path = "../../tests/unit/sidebar.rs"]
mod tests;
