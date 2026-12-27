//! Coalesced reads for tabs, agent activity and notifications. Only a
//! contiguous suffix is applied to an existing transcript. Build the initial
//! transcript (including inherited turns and token counts) on a worker.
use super::*;
use runtime::engine::{
    Capabilities,
    configuration::Configuration,
    read::{Event, Fact},
};
use std::collections::BTreeSet;

#[derive(Default)]
pub(super) struct Pending {
    running: bool,
    again: bool,
    generation: u64,
}

impl Pending {
    pub(super) fn invalidate(&mut self) {
        self.generation += 1;
        self.again = self.running;
    }
}

struct Read {
    id: String,
    cursor: u64,
    workflow: bool,
    agent: bool,
    initial: bool,
    inherit: bool,
    busy: bool,
    usage: context_usage::Usage,
}

enum History {
    Initial(Box<Transcript>),
    Suffix(Vec<Event>),
}

struct Feed {
    history: History,
    usage: context_usage::Usage,
    title: Option<String>,
    capabilities: Option<Capabilities>,
    status: Option<String>,
    settings: Option<Configuration>,
}

enum Changes {
    Chat(Box<Feed>),
    Workflow(Box<workflow::Changes>),
    Status(String),
}

impl Read {
    fn new(chat: &Chat) -> Self {
        Self {
            id: chat.id.clone(),
            cursor: chat.cursor(),
            workflow: chat.workflow.is_some(),
            agent: chat.agent,
            initial: chat.transcript.position == 0 && chat.transcript.inherited == 0,
            inherit: chat.fork_at.is_some(),
            busy: chat.busy,
            usage: chat.transcript.usage.clone(),
        }
    }

    fn fetch(self, store: &Chats, status_only: bool, settings: bool) -> Result<Changes> {
        let id = &self.id;
        if self.workflow {
            return Ok(Changes::Workflow(Box::new(workflow::Changes::read(
                store,
                id,
                self.cursor,
            )?)));
        }
        let status = self
            .agent
            .then(|| store.engine().agent_status(id))
            .transpose()?
            .map(|s| s.as_str().replace('_', " "));
        if status_only && let Some(status) = status {
            return Ok(Changes::Status(status));
        }
        let events = store.events(id, self.cursor)?;
        let capabilities = (!self.busy || self.agent)
            .then(|| store.engine().capabilities(id, 0))
            .transpose()?;
        let load = !self.agent
            && (settings
                || events
                    .iter()
                    .any(|e| matches!(e.fact, Fact::ConfigChanged(_) | Fact::ConfigResolved(_))));
        let title = events
            .iter()
            .rev()
            .find_map(Chat::event_title)
            .map(str::to_owned);
        let mut usage = self.usage;
        let mut initial = Transcript::default();
        if self.initial && self.inherit {
            let (segments, context) = store.engine().inherited_view(id)?;
            initial.inherit(segments);
            for message in context {
                usage.message(&message);
            }
        }
        for event in &events {
            usage.record(&event.fact);
        }
        let history = if self.initial {
            initial.replay(events, self.agent || !self.busy);
            History::Initial(Box::new(initial))
        } else {
            History::Suffix(events)
        };
        Ok(Changes::Chat(Box::new(Feed {
            history,
            usage,
            title,
            capabilities,
            status,
            settings: load.then(|| store.settings(id)).transpose()?,
        })))
    }
}

impl Chat {
    fn cursor(&self) -> u64 {
        self.workflow
            .as_ref()
            .map_or(self.transcript.position, Workflow::cursor)
    }

    pub(super) fn loading(&self) -> bool {
        self.refresh.running && self.cursor() == 0
    }

    /// Also called synchronously before mounting the window, and at ordered
    /// local worker barriers where later stream fragments depend on this read.
    pub(super) fn refresh(&mut self, store: &Chats) -> Result<()> {
        let changes = Read::new(self).fetch(store, false, false)?;
        self.install(changes);
        Ok(())
    }

    fn install(&mut self, changes: Changes) {
        match changes {
            Changes::Status(status) => self.status = status,
            Changes::Workflow(changes) => {
                if let Some(workflow) = &mut self.workflow {
                    self.title = workflow.update(*changes);
                    self.status = workflow.status().into();
                }
            }
            Changes::Chat(feed) => self.append(*feed),
        }
    }

    fn append(&mut self, feed: Feed) {
        let first = self.transcript.turns.len() == self.transcript.inherited;
        match feed.history {
            History::Initial(initial) => self.transcript = *initial,
            History::Suffix(events) => self.transcript.replay(events, self.agent || !self.busy),
        }
        self.transcript.usage = feed.usage;
        self.update_title(first, feed.title.as_deref());
        if let Some(c) = feed.capabilities {
            self.accepts_input = c.can_message;
            self.can_configure = c.can_configure;
            self.resumable = c.can_resume;
        }
        if let Some(status) = feed.status {
            self.status = status;
        }
        if let Some(settings) = feed.settings {
            self.show_settings(settings);
        }
    }
}

impl Desktop {
    /// A visible phase also owns a visible agent transcript.
    fn visible_chats(&self) -> BTreeSet<usize> {
        self.mounted
            .iter()
            .filter(|id| !self.tabs[id].is_browser())
            .flat_map(|id| std::iter::once(self.tabs[id].page.index).chain(self.phase_agent(*id)))
            .collect()
    }

    /// A hidden tab keeps its draft and view state. Only recently displayed
    /// transcripts remain resident. Never evict visible panes or live workers.
    pub(super) fn trim_transcripts(&mut self) {
        const INACTIVE: usize = 8;
        let visible = self.visible_chats();
        self.recent.retain(|i| !visible.contains(i));
        let mut budget = INACTIVE;
        for &i in self.recent.iter().rev() {
            let chat = &mut self.chats[i];
            if chat.busy || chat.configuring {
                continue;
            }
            if budget > 0 && !chat.removed {
                budget -= 1;
            } else {
                chat.transcript = Transcript::default();
                // Discard both an in-flight read and any queued refresh.
                // Reopening the tab will request a fresh full load.
                chat.refresh.generation += 1;
                chat.refresh.again = false;
                chat.can_configure = false;
                self.markdown.evict(i);
            }
        }
        self.recent.retain(|&i| {
            let chat = &self.chats[i];
            chat.busy
                || chat.configuring
                || (!chat.removed && (chat.refresh.running || chat.cursor() > 0))
        });
        self.recent.extend(
            visible
                .into_iter()
                .filter(|&i| self.chats[i].workflow.is_none()),
        );
    }

    pub(super) fn refresh_changed(
        &mut self,
        changed: Option<&BTreeSet<String>>,
        cx: &mut Context<Self>,
    ) {
        let visible = self.visible_chats();
        for i in 0..self.chats.len() {
            let c = &self.chats[i];
            if changed.is_some_and(|ids| !ids.contains(&c.id)) {
                continue;
            }
            if visible.contains(&i)
                || c.workflow.is_some()
                || c.agent && c.parent.is_some_and(|p| visible.contains(&p))
            {
                self.request_refresh(i, false, cx);
            }
        }
    }

    pub(super) fn request_refresh(&mut self, index: usize, settings: bool, cx: &mut Context<Self>) {
        let status_only = self.chats[index].agent && !self.visible_chats().contains(&index);
        let chat = &mut self.chats[index];
        if chat.removed || chat.busy || chat.options.is_some() {
            return;
        }
        if chat.refresh.running {
            chat.refresh.again = true;
            return;
        }
        chat.refresh.running = true;
        let generation = chat.refresh.generation;
        let read = Read::new(chat);
        let cursor = read.cursor;
        let store = self.store.clone();
        let task = cx.background_executor().spawn(async move {
            read.fetch(&store, status_only, settings)
                .map_err(|e| e.to_string())
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let follow = this.following();
                let chat = &mut this.chats[index];
                chat.refresh.running = false;
                let again = std::mem::take(&mut chat.refresh.again);
                if chat.removed || chat.busy || chat.options.is_some() {
                    return;
                }
                if generation == chat.refresh.generation && cursor == chat.cursor() {
                    match result {
                        Ok(changes) => chat.install(changes),
                        Err(e) => chat.error = Some(e),
                    }
                    if chat.workflow.is_some() {
                        if chat.expanded {
                            this.sidebar_rows.take();
                        }
                        this.refresh_phase_agents(index, cx);
                    }
                    this.follow(&follow);
                    cx.notify();
                }
                if again {
                    this.request_refresh(index, true, cx);
                }
            });
        })
        .detach();
    }

    fn refresh_phase_agents(&mut self, index: usize, cx: &mut Context<Self>) {
        let agents: BTreeSet<_> = self
            .mounted
            .iter()
            .filter(|id| self.tabs[id].page.index == index)
            .filter_map(|&id| self.phase_agent(id))
            .collect();
        for i in agents {
            self.request_refresh(i, false, cx);
        }
        self.trim_transcripts();
    }

    pub(super) fn discover_children(&mut self, cx: &mut Context<Self>) {
        if self.discovering {
            self.discover_again = true;
            return;
        }
        self.discovering = true;
        let store = self.store.clone();
        let known = sidebar::known(&self.chats);
        let task = cx
            .background_executor()
            .spawn(async move { sidebar::Changes::read(&store, known).map_err(|e| e.to_string()) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.discovering = false;
                match result {
                    Ok(changes) => {
                        let start = this.chats.len();
                        changes.merge(&mut this.chats);
                        this.sidebar_rows.take();
                        let visible = this.visible_chats();
                        for i in start..this.chats.len() {
                            if this.chats[i].agent
                                && (visible.contains(&i)
                                    || this.chats[i].parent.is_some_and(|p| visible.contains(&p)))
                            {
                                this.request_refresh(i, false, cx);
                            }
                        }
                        this.trim_transcripts();
                        cx.notify();
                    }
                    Err(e) => eprintln!("Refreshing sidebar: {e}"),
                }
                if std::mem::take(&mut this.discover_again) {
                    this.discover_children(cx);
                }
            });
        })
        .detach();
    }
}
