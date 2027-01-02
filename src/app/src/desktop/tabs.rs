//! Window-local views. Execution, approvals and transcript data belong to Chat.
use super::{
    layout::{Axis, Id, Layout, Placement},
    *,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PhaseView {
    pub name: String,
    /// None follows the latest attempt.
    pub attempt: Option<u64>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Page {
    pub index: usize,
    pub phase: Option<PhaseView>,
}
impl From<usize> for Page {
    fn from(index: usize) -> Self {
        Self { index, phase: None }
    }
}
/// An open live trace folds when the answer arrives. Distinguish the
/// executor too, since a phase tab can follow a different agent on retry.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct WorkKey {
    pub chat: usize,
    pub turn: usize,
    /// First activity after the preceding update. None identifies the whole completed turn.
    pub group: Option<usize>,
}

pub(super) struct Tab {
    #[cfg(windows)]
    pub browser: Option<browser::Pane>,
    pub page: Page,
    pub graph: workflow::View,
    pub input: Entity<InputState>,
    pub images: Vec<attachments::ImageSlot>,
    pub draft_tokens: usize,
    /// Pending prompt ID, cleared if a stop or failure invalidates the check.
    pub checking_input: Option<String>,
    pub send_menu: Option<SendMode>,
    pub draft_target: Option<Destination>,
    pub turns: ListState,
    pub pane_size: std::cell::Cell<Size<Pixels>>,
    pub selection: view::Selection,
    pub composer_bounds: Rc<std::cell::Cell<Bounds<Pixels>>>,
    pub strip: ScrollHandle,
    pub jumped_to: Option<usize>,
    pub selector: Entity<TurnSelector>,
    pub disclosed: BTreeSet<WorkKey>,
    pub tool_details: BTreeSet<(WorkKey, usize)>,
    /// Expanded messages, by chat and turn.
    pub messages: BTreeSet<(usize, usize)>,
    pub confirm_close: bool,
    _subscription: Subscription,
}
impl Tab {
    fn new(id: Id, page: Page, window: &mut Window, cx: &mut Context<Desktop>) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .auto_grow(1, 6)
                .placeholder("Message Syzygy…")
        });
        let subscription = cx.subscribe(
            &input,
            move |this: &mut Desktop, input, event: &InputEvent, cx| {
                if !this.tabs.contains_key(&id) {
                    return;
                }
                match event {
                    InputEvent::Focus if this.layout.visible().contains(&id) => {
                        if this.focused != id {
                            this.focus_tab(id, cx);
                            this.save_layout();
                        }
                    }
                    InputEvent::Change => {
                        let value = input.read(cx).value();
                        let destination = this.destination(id);
                        let tab = this.tabs.get_mut(&id).unwrap();
                        tab.send_menu = None;
                        tab.images.retain(|image| value.contains(&image.marker()));
                        let Some(dest) = destination else { return };
                        tab.draft_tokens = context_usage::tokens(&value);
                        tab.confirm_close = false;
                        if value.trim().is_empty() {
                            tab.draft_target = None
                        } else {
                            tab.draft_target.get_or_insert(dest);
                        }
                        cx.notify()
                    }
                    InputEvent::Blur => {
                        this.dismiss_send_menu(id, cx);
                    }
                    _ => {}
                }
            },
        );
        let turns = ListState::new(0, ListAlignment::Top, px(400.));
        turns.set_scroll_handler(cx.listener(move |this, _, _, cx| {
            if let Some(tab) = this.tabs.get_mut(&id) {
                tab.jumped_to = None;
                cx.notify();
            }
        }));
        let parent = cx.weak_entity();
        let selector = cx.new(|cx| TurnSelector::new(parent, id, window, cx));
        Self {
            #[cfg(windows)]
            browser: None,
            page,
            graph: Default::default(),
            input,
            images: Vec::new(),
            strip: ScrollHandle::new(),
            draft_tokens: 0,
            checking_input: None,
            send_menu: None,
            turns,
            pane_size: Default::default(),
            selection: view::Selection::new(cx),
            composer_bounds: Default::default(),
            selector,
            jumped_to: None,
            disclosed: Default::default(),
            tool_details: Default::default(),
            messages: Default::default(),
            draft_target: None,
            confirm_close: false,
            _subscription: subscription,
        }
    }
    pub fn is_browser(&self) -> bool {
        #[cfg(windows)]
        {
            self.browser.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
    pub fn following(&self) -> bool {
        let count = self.turns.item_count();
        // The scrollbar estimates the height of unmeasured turns. Only a
        // measured last turn (or an explicit end request) establishes the end.
        self.turns.logical_scroll_top().item_ix >= count
            || self
                .turns
                .bounds_for_item(count - 1)
                .is_some_and(|last| last.bottom() < self.turns.viewport_bounds().bottom() + px(40.))
    }

    pub fn scroll_to_bottom(&self) {
        self.turns.scroll_to(ListOffset {
            item_ix: self.turns.item_count(),
            offset_in_item: px(0.),
        });
    }
}

#[derive(Serialize, Deserialize)]
struct Saved {
    version: u8,
    workspace: String,
    layout: Layout,
    focused: Id,
    pages: BTreeMap<Id, (String, Option<PhaseView>)>,
    width: Option<f32>,
    #[serde(default)]
    unread: BTreeSet<String>,
    /// Chats the operator has placed in the sidebar, top to bottom.
    #[serde(default)]
    order: Vec<String>,
}

impl Desktop {
    pub(super) fn conversation_index(&self, who: &str) -> Option<usize> {
        self.chats.iter().position(|c| c.id == who && !c.removed)
    }

    /// A transcript or workflow entry can be visible before its conversation reaches the
    /// sidebar. Resolve by ID at click time, retrying discovery off the UI thread.
    pub(super) fn conversation_click(
        who: &str,
    ) -> impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static {
        let who = who.to_owned();
        move |this, event, window, cx| {
            let beside = event.modifiers().shift;
            if let Some(i) = this.conversation_index(&who) {
                this.open_page(i.into(), beside, window, cx);
                return;
            }
            let source = this.focused;
            let who = who.clone();
            let task = this.read_children(cx);
            cx.spawn_in(window, async move |this, cx| {
                let result = task.await;
                let _ = this.update_in(cx, |this, window, cx| {
                    if this.focused != source {
                        return;
                    }
                    let result = result.map(|changes| this.merge_children(changes, cx));
                    if let Some(i) = this.conversation_index(&who) {
                        this.open_page(i.into(), beside, window, cx);
                    } else {
                        this.chats[this.active].error =
                            Some(result.err().unwrap_or_else(|| {
                                "This conversation is no longer available.".into()
                            }));
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    fn layout_path(&self) -> PathBuf {
        self.home.directory.join("desktop-layout.json")
    }
    pub(super) fn save_layout(&self) {
        // Keep presentation state out of the execution log. Never persist prompts,
        // pending drafts, credentials, or ephemeral indices into the chat list.
        let pages: BTreeMap<_, _> = self
            .tabs
            .iter()
            .filter_map(|(&id, t)| {
                let chat = &self.chats[t.page.index];
                (!t.is_browser() && chat.options.is_none() && !chat.removed)
                    .then(|| (id, (chat.id.clone(), t.page.phase.clone())))
            })
            .collect();
        let unread = self.chats.iter().filter(|c| c.unread && !c.removed);
        let saved = self
            .chats
            .iter()
            .filter(|c| !c.removed && c.options.is_none());
        let mut placed: Vec<_> = saved.filter_map(|c| Some((c.rank?, &c.id))).collect();
        placed.sort();
        let data = Saved {
            version: 1,
            workspace: self.store.engine().workspace().into(),
            layout: self.layout.clone(),
            focused: self.focused,
            pages,
            width: self.sidebar_width.map(f32::from),
            unread: unread.map(|chat| chat.id.clone()).collect(),
            order: placed.into_iter().map(|(_, id)| id.clone()).collect(),
        };
        let path = self.layout_path();
        let save = || -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?
            }
            runtime::storage::replace_projection(&path, &serde_json::to_vec(&data)?)
        };
        if let Err(e) = save() {
            eprintln!("Could not save desktop layout: {e}")
        }
    }

    pub(super) fn init_tabs(
        &mut self,
        requested: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Ok(data) = std::fs::read(self.layout_path())
            && let Ok(mut saved) = serde_json::from_slice::<Saved>(&data)
            && saved.version == 1
            && saved.workspace == self.store.engine().workspace()
        {
            for chat in &mut self.chats {
                chat.unread = saved.unread.contains(&chat.id);
                chat.rank = saved.order.iter().position(|id| *id == chat.id);
            }
            let pages: BTreeMap<_, _> = saved
                .pages
                .into_iter()
                .filter_map(|(id, (key, phase))| {
                    let index = self
                        .chats
                        .iter()
                        .position(|c| c.id == key && !c.removed && !c.archived)?;
                    if phase.is_some() && self.chats[index].workflow.is_none() {
                        return None;
                    }
                    Some((id, Page { index, phase }))
                })
                .collect();
            if saved
                .layout
                .restore(|id| id < usize::MAX / 2 && pages.contains_key(&id))
            {
                // Startup supplies a fresh fallback only when no chat was requested.
                if requested.is_none()
                    && self.chats[self.active].options.is_some()
                    && self.active + 1 == self.chats.len()
                {
                    self.chats.pop();
                }
                self.layout = saved.layout;
                self.sidebar_width = saved.width.filter(|n| *n >= 12.).map(px);
                for id in self.layout.ids() {
                    let page = pages[&id].clone();
                    self.tabs.insert(id, Tab::new(id, page, window, cx));
                }
                let visible = self.layout.visible();
                self.focused = if visible.contains(&saved.focused) {
                    saved.focused
                } else {
                    visible[0]
                };
                self.active = self.tabs[&self.focused].page.index;
            }
        }
        if self.tabs.is_empty() {
            let id = self.make_tab(self.active.into(), window, cx);
            self.layout = Layout::group(id);
            self.focused = id;
        }
        if let Some(index) = requested {
            self.select(index, window, cx)
        } else {
            self.show_tab(self.focused, window, cx);
        }
    }

    fn reveal_tab(&mut self, id: Id) {
        if let Some(Layout::Group { tabs, .. }) = self.layout.group_for(id)
            && let Some(position) = tabs.iter().position(|i| *i == id)
        {
            self.tabs[&id].strip.scroll_to_item(position * 2);
        }
    }

    pub(super) fn load_page(&mut self, id: Id, cx: &mut Context<Self>) {
        self.reveal_tab(id);
        if self.tabs[&id].is_browser() {
            return;
        }
        let index = self.tabs[&id].page.index;
        self.chats[index].prepare(&self.home);
        self.request_refresh(index, true, cx);
        // Children can change while their parent's tab is hidden.
        if self.chats[index].workflow.is_none() {
            for child in self.chats[index].children.clone() {
                if self.chats[child].agent {
                    self.request_refresh(child, false, cx);
                }
            }
        }
        if let Some(agent) = self.phase_agent(id) {
            self.request_refresh(agent, false, cx);
        }
    }

    pub(super) fn make_tab(
        &mut self,
        page: Page,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Id {
        self.next_id = self
            .next_id
            .max(self.tabs.keys().next_back().copied().unwrap_or(0))
            + 1;
        let id = self.next_id;
        self.tabs.insert(id, Tab::new(id, page, window, cx));
        id
    }
    pub(super) fn focus_tab(&mut self, id: Id, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(&id) else {
            return;
        };
        let index = tab.page.index;
        if self.focused != id {
            self.panel = None;
        }
        self.focused = id;
        self.active = index;
        self.layout.select(id);
        self.workspaces[self.chats[index].workspace].collapsed = false;
        if tab.page.phase.is_some() {
            self.chats[index].expanded = true;
        }
        let mut parent = self.chats[index].parent;
        while let Some(i) = parent {
            self.chats[i].expanded = true;
            parent = self.chats[i].parent
        }
        cx.notify();
    }
    pub(super) fn focus_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(windows)]
        if let Some(pane) = &self.tabs[&self.focused].browser {
            pane.focus_address(window, cx);
            return;
        }
        #[cfg(windows)]
        self.leave_page(window);
        let tab = &self.tabs[&self.focused];
        if self.destination(self.focused).is_none() {
            window.focus(&tab.selection.focus);
        } else {
            tab.input.update(cx, |input, cx| input.focus(window, cx))
        }
    }
    fn show_tab(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        if !self.tabs.contains_key(&id) {
            return;
        }
        self.editing = false;
        self.panel = None;
        self.searching = false;
        self.focus_tab(id, cx);
        // Closing or moving a tab can reveal a background tab in another group.
        let mounted: BTreeSet<_> = self.layout.visible().into_iter().collect();
        let old = std::mem::replace(&mut self.mounted, mounted.clone());
        for &shown in mounted.difference(&old) {
            self.load_page(shown, cx)
        }
        if old.contains(&id) {
            self.reveal_tab(id)
        }
        self.trim_transcripts(cx);
        self.focus_input(window, cx);
        self.save_layout();
    }
    pub(super) fn open_tab(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        self.history.visit(self.focused, id);
        self.show_tab(id, window, cx)
    }
    pub(super) fn select(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.open_page(index.into(), false, window, cx)
    }
    pub(super) fn open_page(
        &mut self,
        page: Page,
        beside: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.chats[page.index].removed {
            return;
        }
        if !beside
            && let Some(id) = std::iter::once(self.focused)
                .chain(self.layout.visible())
                .chain(self.layout.ids())
                .find(|id| !self.tabs[id].is_browser() && self.tabs[id].page == page)
        {
            self.open_tab(id, window, cx);
            return;
        }
        let id = self.make_tab(page, window, cx);
        let how = if beside {
            Placement::Edge(Axis::Across, false)
        } else {
            Placement::InGroup
        };
        self.layout.dock(id, self.focused, how);
        self.open_tab(id, window, cx);
    }
    pub(super) fn split(
        &mut self,
        at: Id,
        axis: Axis,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(windows)]
        if let Some(pane) = &self.tabs[&at].browser {
            self.open_browser(
                at,
                pane.url.clone(),
                Placement::Edge(axis, false),
                window,
                cx,
            );
            return;
        }
        let id = self.make_tab(self.tabs[&at].page.clone(), window, cx);
        self.layout.dock(id, at, Placement::Edge(axis, false));
        self.open_tab(id, window, cx);
    }
    pub(super) fn navigate(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.history.step(self.focused, forward) {
            self.show_tab(id, window, cx)
        }
    }
    pub(super) fn close_tab(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(&id) else {
            return;
        };
        if !tab.confirm_close && !tab.input.read(cx).value().is_empty() {
            tab.confirm_close = true;
            cx.notify();
            return;
        }
        let chat = tab.page.index;
        self.tabs.remove(&id);
        #[cfg(windows)]
        self.remove_embedded(id);
        if self.chats[chat].options.is_some()
            && !self.chats[chat].busy
            && !self.tabs.values().any(|t| t.page.index == chat)
        {
            self.chats[chat].removed = true;
        }
        self.remove_orphans(window, cx)
    }
    pub(super) fn remove_orphans(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tabs.retain(|_, t| !self.chats[t.page.index].removed);
        self.history.back.retain(|i| self.tabs.contains_key(i));
        self.history.forward.retain(|i| self.tabs.contains_key(i));
        if !self.layout.retain(&mut |id| self.tabs.contains_key(&id)) {
            let ws = self.chats[self.active].workspace;
            let mut options = self.options.clone();
            options.workspace = self.workspaces[ws].path.clone();
            let draft = sidebar::draft(&mut self.chats, ws, options);
            let id = self.make_tab(draft.into(), window, cx);
            self.layout = Layout::group(id);
        }
        let visible = self.layout.visible();
        let next = if visible.contains(&self.focused) {
            self.focused
        } else {
            visible[0]
        };
        self.show_tab(next, window, cx)
    }

    pub(super) fn set_input(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.tabs.get_mut(&self.focused).unwrap();
        tab.images.clear();
        tab.input
            .update(cx, |input, cx| input.set_value(text, window, cx));
    }
    pub(super) fn clear_sent(
        &mut self,
        id: Id,
        sent: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(t) = self.tabs.get_mut(&id)
            && t.input.read(cx).value().as_ref() == sent
        {
            t.draft_target = None;
            t.input
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
    }
}
