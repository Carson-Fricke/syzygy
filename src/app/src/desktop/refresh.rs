//! Coalesced reads for tabs, agent activity and notifications. Only a
//! contiguous suffix is applied to an existing transcript. Build the initial
//! transcript (including inherited turns and token counts) on a worker, and
//! free transcripts there too. Either can take longer than a frame.
use super::*;
use runtime::engine::{
    Capabilities, Lifecycle,
    configuration::Configuration,
    read::{Event, Fact},
};
use std::collections::BTreeSet;

mod pending;
pub(super) use pending::Pending;

struct Read {
    id: String,
    cursor: u64,
    workflow: bool,
    agent: bool,
    initial: bool,
    inherit: bool,
    busy: bool,
    /// Leave what the chat accepts for the next read. Finding out folds the
    /// whole log again, and the transcript can show meanwhile.
    show_first: bool,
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
    status: Option<Lifecycle>,
    settings: Option<Configuration>,
}

enum Changes {
    Chat(Box<Feed>),
    Workflow(Box<runtime::engine::WorkflowGraph>),
    Status(Lifecycle, Option<runtime::engine::read::RequestUsage>),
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
            show_first: false,
            usage: chat.transcript.usage.clone(),
        }
    }

    fn fetch(
        self,
        store: &Chats,
        status_only: bool,
        settings: bool,
        inspect: bool,
    ) -> Result<Changes> {
        let id = &self.id;
        if self.workflow {
            return Ok(Changes::Workflow(Box::new(
                store.engine().workflow_graph(id, None)?,
            )));
        }
        let status = self
            .agent
            .then(|| store.engine().agent_status(id))
            .transpose()?;
        if status_only && let Some(status) = status {
            let requests = if inspect {
                let mut requests = self.usage.requests;
                requests.refresh(store.engine(), id)?;
                Some(requests)
            } else {
                None
            };
            return Ok(Changes::Status(status, requests));
        }
        let events = store.events(id, self.cursor)?;
        // With nothing to show, this reports why.
        let check = !self.show_first || events.is_empty();
        let capabilities = (check && (!self.busy || self.agent))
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
            usage.record(event);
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

    /// A saved chat of the operator's that nothing runs or changes now.
    fn startable(&self) -> bool {
        !self.busy
            && !self.configuring
            && !self.removed
            && !self.agent
            && self.workflow.is_none()
            && self.options.is_none()
    }

    pub(super) fn loading(&self) -> bool {
        self.refresh.running() && self.cursor() == 0
    }

    /// Also called synchronously before mounting the window, and at ordered
    /// local worker barriers where later stream fragments depend on this read.
    pub(super) fn refresh(&mut self, store: &Chats) -> Result<()> {
        let changes = Read::new(self).fetch(store, false, false, false)?;
        self.install(changes);
        Ok(())
    }

    fn install(&mut self, changes: Changes) {
        match changes {
            Changes::Status(status, requests) => {
                self.agent_status = Some(status);
                if let Some(requests) = requests {
                    self.transcript.usage.requests = requests;
                }
            }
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
        let before = self.transcript.turns.len();
        match feed.history {
            History::Initial(initial) => self.transcript = *initial,
            History::Suffix(events) => self.transcript.replay(events, self.agent || !self.busy),
        }
        self.transcript.usage = feed.usage;
        self.turns_added(before, feed.title.as_deref());
        if let Some(c) = feed.capabilities {
            self.accepts_input = c.can_message;
            self.can_configure = c.can_configure;
            self.resumable = c.can_resume;
            self.checking = false;
        }
        self.agent_status = feed.status;
        if let Some(settings) = feed.settings {
            self.show_settings(settings);
        }
    }
}

/// A long transcript takes longer than a frame to free.
fn free(value: impl Send + 'static, cx: &App) {
    cx.background_executor()
        .spawn(async move { drop(value) })
        .detach();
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
    pub(super) fn trim_transcripts(&mut self, cx: &App) {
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
                free(std::mem::take(&mut chat.transcript), cx);
                // Reopening the tab will request a fresh full load.
                chat.refresh.discard();
                chat.can_configure = false;
                chat.checking = false;
                self.markdown.evict(i);
            }
        }
        self.recent.retain(|&i| {
            let chat = &self.chats[i];
            chat.busy
                || chat.configuring
                || (!chat.removed && (chat.refresh.running() || chat.cursor() > 0))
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
                || self.inspecting_agent(i)
            {
                self.request_refresh(i, false, cx);
            }
        }
    }

    /// Start the idle chats that a change gave work nobody typed, such as the
    /// end of a background task. A running chat reads its own news.
    pub(super) fn wake_changed(
        &self,
        changed: Option<&BTreeSet<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let idle: Vec<_> = self
            .chats
            .iter()
            .filter(|c| changed.is_none_or(|ids| ids.contains(&c.id)))
            .filter(|c| c.startable() && self.store.drove(&c.id))
            .map(|c| c.id.clone())
            .collect();
        if idle.is_empty() {
            return;
        }
        let store = self.store.clone();
        let task = cx.background_executor().spawn(async move {
            idle.into_iter()
                .filter(|id| store.wake(id).unwrap_or(false))
                .collect::<Vec<_>>()
        });
        cx.spawn_in(window, async move |this, cx| {
            let woken = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                for id in woken {
                    let index = this.chats.iter().position(|c| c.id == id && c.startable());
                    if let Some(index) = index {
                        this.start(index, None, window, cx);
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn request_refresh(&mut self, index: usize, settings: bool, cx: &mut Context<Self>) {
        let status_only = self.chats[index].agent && !self.visible_chats().contains(&index);
        let inspect = status_only && self.inspecting_agent(index);
        let chat = &mut self.chats[index];
        if chat.removed || chat.busy || chat.options.is_some() {
            return;
        }
        let Some(generation) = chat.refresh.start() else {
            return;
        };
        let mut read = Read::new(chat);
        // What an agent accepts decides who a message goes to, so it never
        // shows without that.
        read.show_first = read.initial && !read.agent && !read.workflow;
        let (cursor, show_first) = (read.cursor, read.show_first);
        let store = self.store.clone();
        let task = cx.background_executor().spawn(async move {
            read.fetch(&store, status_only, settings, inspect)
                .map_err(|e| e.to_string())
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let follow = this.following();
                let chat = &mut this.chats[index];
                let (current, again) = chat.refresh.finish(generation);
                if chat.removed || chat.busy || chat.options.is_some() {
                    free(result, cx);
                    return;
                }
                if current && cursor == chat.cursor() {
                    chat.checking = show_first && result.is_ok();
                    match result {
                        Ok(changes) => chat.install(changes),
                        Err(e) => chat.error = Some(e),
                    }
                    if chat.workflow.is_some() {
                        this.refresh_phase_agents(index, cx);
                    }
                    this.follow(&follow);
                    cx.notify();
                } else {
                    free(result, cx);
                }
                if again || this.chats[index].checking {
                    this.request_refresh(index, again, cx);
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
        self.trim_transcripts(cx);
    }

    pub(super) fn read_children(
        &self,
        cx: &Context<Self>,
    ) -> Task<std::result::Result<sidebar::Changes, String>> {
        let store = self.store.clone();
        let known = sidebar::known(&self.chats);
        cx.background_executor()
            .spawn(async move { sidebar::Changes::read(&store, known).map_err(|e| e.to_string()) })
    }

    pub(super) fn merge_children(&mut self, changes: sidebar::Changes, cx: &mut Context<Self>) {
        let start = self.chats.len();
        changes.merge(&mut self.chats);
        let visible = self.visible_chats();
        for i in start..self.chats.len() {
            if self.chats[i].agent
                && (visible.contains(&i)
                    || self.chats[i].parent.is_some_and(|p| visible.contains(&p))
                    || self.inspecting_agent(i))
            {
                self.request_refresh(i, false, cx);
            }
        }
        self.trim_transcripts(cx);
        cx.notify();
    }

    pub(super) fn discover_children(&mut self, cx: &mut Context<Self>) {
        if self.discovering {
            self.discover_again = true;
            return;
        }
        self.discovering = true;
        let task = self.read_children(cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.discovering = false;
                match result {
                    Ok(changes) => this.merge_children(changes, cx),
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
