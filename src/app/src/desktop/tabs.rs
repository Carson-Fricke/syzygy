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
    pub live_group: Option<usize>,
}

pub(super) struct Tab {
    #[cfg(windows)]
    pub browser: Option<browser::Pane>,
    pub page: Page,
    pub input: Entity<InputState>,
    pub draft_tokens: usize,
    pub draft_target: Option<workflow::Destination>,
    /// Workflows scroll as one document. Chat views measure only nearby turns.
    pub scroll: ScrollHandle,
    pub turns: ListState,
    pub selection: view::Selection,
    pub composer_bounds: Rc<std::cell::Cell<Bounds<Pixels>>>,
    pub strip: ScrollHandle,
    pub jumped_to: Option<usize>,
    pub selector: Entity<TurnSelector>,
    pub disclosed: BTreeSet<WorkKey>,
    pub tool_details: BTreeSet<(WorkKey, usize)>,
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
                        let dest = this.destination(id);
                        let tab = this.tabs.get_mut(&id).unwrap();
                        tab.draft_tokens = context_usage::tokens(&value);
                        tab.confirm_close = false;
                        if value.trim().is_empty() {
                            tab.draft_target = None
                        } else {
                            tab.draft_target.get_or_insert(dest);
                        }
                        cx.notify()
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
        let scroll = ScrollHandle::new();
        scroll.scroll_to_bottom();
        let parent = cx.weak_entity();
        let selector = cx.new(|cx| TurnSelector::new(parent, id, window, cx));
        Self {
            #[cfg(windows)]
            browser: None,
            page,
            input,
            strip: ScrollHandle::new(),
            draft_tokens: 0,
            scroll,
            turns,
            selection: view::Selection::new(cx),
            composer_bounds: Default::default(),
            selector,
            jumped_to: None,
            disclosed: Default::default(),
            tool_details: Default::default(),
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
        let distance = if self.page.phase.is_some() {
            self.scroll.offset().y + self.scroll.max_offset().height
        } else {
            self.turns.scroll_px_offset_for_scrollbar().y
                + self.turns.max_offset_for_scrollbar().height
        };
        distance < px(40.)
    }

    pub fn scroll_to_bottom(&self) {
        if self.page.phase.is_some() {
            self.scroll.scroll_to_bottom()
        } else {
            self.turns.scroll_to(ListOffset {
                item_ix: self.turns.item_count(),
                offset_in_item: px(0.),
            });
        }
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
}

impl Desktop {
    fn layout_path(&self) -> PathBuf {
        self.home.accounts.directory().join("desktop-layout.json")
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
        let data = Saved {
            version: 1,
            workspace: self.store.engine().workspace().into(),
            layout: self.layout.clone(),
            focused: self.focused,
            pages,
            width: self.sidebar_width.map(f32::from),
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

    pub(super) fn load_page(&mut self, id: Id) {
        self.reveal_tab(id);
        if self.tabs[&id].is_browser() {
            return;
        }
        let index = self.tabs[&id].page.index;
        self.refresh_page(index);
        if let Some(agent) = self.phase_agent(id) {
            self.refresh_page(agent)
        }
    }

    fn refresh_page(&mut self, index: usize) {
        let chat = &mut self.chats[index];
        chat.prepare(&self.home);
        if chat.options.is_none() && !chat.busy {
            let loaded = if chat.workflow.is_some() || chat.agent {
                Ok(())
            } else {
                chat.load(&self.store)
            };
            if let Err(e) = loaded.and_then(|()| chat.refresh(&self.store)) {
                chat.error = Some(e.to_string())
            }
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
        self.tabs[&self.focused]
            .input
            .update(cx, |input, cx| input.focus(window, cx))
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
            self.load_page(shown)
        }
        if old.contains(&id) {
            self.reveal_tab(id)
        }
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
        self.tabs[&self.focused]
            .input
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
