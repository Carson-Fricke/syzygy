//! GPUI host for the same conversations and provider bindings as the CLI.
mod branches;
#[cfg(windows)]
pub(crate) mod browser;
mod layout;
mod motion;
mod navigation;
mod tabs;
mod workflow;
mod workspace;
use layout::{Id, Layout};
use tabs::Tab;
use workflow::{Destination, Workflow};
mod composer;
mod context_usage;
mod editor;
mod options;
mod panel;
mod sidebar;
mod transcript;
mod turn_selector;
mod view;
mod worker;

use super::{
    ChatOptions, Result,
    agents::Home,
    chats::{Chats, Finish, PAUSED, blocked_message},
    providers,
    settings::{self, Edit},
};
use editor::Editor;
use gpui::{prelude::*, *};
use gpui_component::{
    Root, Theme, ThemeMode, TitleBar,
    input::{Enter, InputEvent, InputState},
};
use panel::{Listing, Panel};
use runtime::{
    contracts::{OutputChannel, model::ServedModel},
    engine::configuration::AgentConfig,
};
use serde_json::Value;
use sidebar::Workspace;
use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    rc::Rc,
    sync::{Arc, mpsc},
};
use transcript::{Transcript, preview};
use turn_selector::TurnSelector;
use uuid::Uuid;
use worker::{Request, Update};

actions!(
    syzygy,
    [
        SendPrompt,
        NewChat,
        NewBrowser,
        AddressBar,
        Dismiss,
        SplitRight,
        SplitDown,
        CloseTab,
        QuickOpen,
        GroupOne,
        GroupTwo,
        GroupThree,
        NextTab,
        PreviousTab
    ]
);

fn shortcuts() -> [KeyBinding; 17] {
    [
        KeyBinding::new("enter", SendPrompt, Some("Composer > Input")),
        KeyBinding::new(
            "shift-enter",
            Enter { secondary: false },
            Some("Composer > Input"),
        ),
        KeyBinding::new("secondary-enter", SendPrompt, Some("Composer > Input")),
        KeyBinding::new("secondary-\\", SplitRight, Some("Syzygy")),
        KeyBinding::new("secondary-shift-\\", SplitDown, Some("Syzygy")),
        KeyBinding::new("secondary-w", CloseTab, Some("Syzygy")),
        KeyBinding::new("secondary-k", QuickOpen, Some("Syzygy")),
        KeyBinding::new("secondary-1", GroupOne, Some("Syzygy")),
        KeyBinding::new("secondary-2", GroupTwo, Some("Syzygy")),
        KeyBinding::new("secondary-3", GroupThree, Some("Syzygy")),
        KeyBinding::new("ctrl-tab", NextTab, Some("Syzygy")),
        KeyBinding::new("ctrl-shift-tab", PreviousTab, Some("Syzygy")),
        KeyBinding::new("secondary-t", NewBrowser, Some("Syzygy")),
        KeyBinding::new("secondary-l", AddressBar, Some("Syzygy")),
        KeyBinding::new("secondary-n", NewChat, Some("Syzygy")),
        KeyBinding::new("escape", Dismiss, Some("Syzygy")),
        KeyBinding::new("escape", Dismiss, Some("Syzygy > Input")),
    ]
}

#[derive(Default)]
struct Chat {
    workspace: usize,
    parent: Option<usize>,
    agent: bool,
    accepts_input: bool,
    can_configure: bool,
    fork_at: Option<u64>,
    archived: bool,
    removed: bool,
    children: Vec<usize>,
    expanded: bool,
    /// How a draft starts, until its first message saves the chat.
    options: Option<ChatOptions>,
    id: String,
    title: String,
    renamed: bool,
    /// A subagent's state.
    status: String,
    /// The settings in effect. A draft has none while its account's first
    /// model is unknown.
    config: Option<AgentConfig>,
    /// The operator changed the draft's settings.
    chosen: bool,
    /// The provider that serves a saved chat.
    served_by: String,
    served: Option<ServedModel>,
    transcript: Transcript,
    workflow: Option<Workflow>,
    busy: bool,
    /// A settings change is being checked.
    configuring: bool,
    stopping: bool,
    /// A run can continue the chat without a new message.
    resumable: bool,
    /// The initial message, submitting tab and draft at the time of submission.
    submitted: Option<(String, Id, String)>,
    /// Actions waiting for the operator, oldest first.
    approvals: VecDeque<(String, mpsc::Sender<bool>)>,
    error: Option<String>,
}

impl Chat {
    /// Settle what an untouched draft would run. Nothing is asked over the
    /// network: a missing catalog leaves the model open until the account's
    /// list has been read.
    fn prepare(&mut self, home: &Home) {
        let Some(options) = &self.options else {
            return;
        };
        if !self.chosen {
            let mut open = false;
            let listed = || {
                let models = providers::last_listed("chatgpt", &home.accounts);
                open = models.is_empty();
                Ok(models)
            };
            let agent = options.agent(&home.catalog, listed);
            let config = agent.and_then(|(name, agent)| options.choose(name.as_deref(), &agent));
            self.config = match config {
                Ok(config) => Some(config),
                Err(error) => {
                    if !open {
                        self.error = Some(error.to_string());
                    }
                    None
                }
            };
        }
        let shown = self.shown();
        self.served = providers::known(&self.provider(), shown.model(), &home.accounts);
    }

    /// Change a draft. Nothing is saved, so nothing can cost anything.
    fn redraft(&mut self, edits: Vec<Edit>, home: &Home) -> Result<()> {
        let mut config = self.shown();
        for edit in edits {
            config = edit.apply(&config, &self.provider())?;
        }
        (self.config, self.chosen) = (Some(config), true);
        self.prepare(home);
        Ok(())
    }

    /// Read a saved chat's settings.
    fn load(&mut self, chats: &Chats) -> Result<()> {
        let saved = chats.settings(&self.id)?;
        self.served_by = saved.effective.resolved.binding.provider.clone();
        self.served = Some(providers::recorded(&saved.effective));
        self.config = Some(saved.config);
        Ok(())
    }

    /// What the chat runs with. While a draft's model is open, the first one
    /// Codex lists stands in for it.
    fn shown(&self) -> AgentConfig {
        self.config.clone().unwrap_or_else(|| {
            let mut listed = runtime::responses::catalog::listed().into_iter();
            let first = listed.next().map(|served| served.id).unwrap_or_default();
            syzygy_agent::coding(first, None)
        })
    }

    fn provider(&self) -> String {
        let now = if self.options.is_some() {
            "chatgpt"
        } else {
            &self.served_by
        };
        let config = self.config.as_ref();
        let named = config.and_then(|config| settings::provider(config, now).ok());
        named.unwrap_or_else(|| now.to_owned())
    }

    fn draft(workspace: usize, options: ChatOptions) -> Self {
        Self {
            workspace,
            id: Uuid::new_v4().to_string(),
            title: "New chat".into(),
            options: Some(options),
            ..Self::default()
        }
    }

    /// Apply what landed in the chat's log since the transcript last looked.
    /// While no run is going, also look whether one could continue the chat.
    fn refresh(&mut self, chats: &Chats) -> Result<()> {
        if let Some(wf) = &mut self.workflow {
            self.title = wf.refresh(chats, &self.id)?;
            self.status = wf.status().into();
            return Ok(());
        }
        if self.transcript.position == 0 && self.fork_at.is_some() && self.transcript.inherited == 0
        {
            self.transcript.inherit(chats.inherited(&self.id)?);
            for message in chats.engine().inherited_context(&self.id)? {
                self.transcript.usage.message(&message);
            }
        }
        for event in chats.events(&self.id, self.transcript.position)? {
            self.apply_event(&event);
            if (self.agent || !self.busy)
                && let runtime::engine::read::Fact::Output(output) = &event.fact
                && let Some(turn) = self.transcript.streaming()
            {
                let text = match output.channel {
                    OutputChannel::Text => &mut turn.partial,
                    OutputChannel::Reasoning => &mut turn.thinking,
                };
                if output.offset == 0 {
                    text.clear()
                }
                text.push_str(&output.text);
            }
        }
        if !self.busy || self.agent {
            let capabilities = chats.engine().capabilities(&self.id, 0)?;
            self.accepts_input = capabilities.can_message;
            self.can_configure = capabilities.can_configure;
            self.resumable = capabilities.can_resume;
        }
        if self.agent {
            self.status = chats
                .engine()
                .agent(&self.id)?
                .status
                .as_str()
                .replace('_', " ");
            return Ok(());
        }
        Ok(())
    }

    fn apply_event(&mut self, event: &runtime::engine::read::Event) {
        let first = self.transcript.turns.len() == self.transcript.inherited;
        self.transcript.apply(event);
        if let runtime::engine::read::Fact::Attributes(changes) = &event.fact
            && let Some(title) = changes.get("title").and_then(Value::as_str)
        {
            self.renamed = true;
            self.title = title.to_owned();
        }
        if first
            && !self.renamed
            && !self.agent
            && let Some(turn) = self.transcript.turns.get(self.transcript.inherited)
        {
            self.title = preview(&turn.prompt);
        }
    }
}

/// Back and forward preserve the identity of each view, including splits.
#[derive(Default)]
struct History {
    back: Vec<usize>,
    forward: Vec<usize>,
}

impl History {
    fn visit(&mut self, current: usize, next: usize) {
        if current != next {
            self.back.push(current);
            self.forward.clear();
        }
    }

    fn step(&mut self, current: usize, forward: bool) -> Option<usize> {
        let (from, to) = if forward {
            (&mut self.forward, &mut self.back)
        } else {
            (&mut self.back, &mut self.forward)
        };
        let next = from.pop()?;
        to.push(current);
        Some(next)
    }
}

struct Desktop {
    history: History,
    show_archived: bool,
    sidebar_width: Option<Pixels>,
    home: Home,
    options: ChatOptions,
    store: Arc<Chats>,
    workspaces: Vec<Workspace>,
    chats: Vec<Chat>,
    /// Saved chats this version cannot read.
    unreadable: usize,
    active: usize,
    #[cfg(windows)]
    browser: browser::Host,
    tabs: BTreeMap<Id, Tab>,
    layout: Layout,
    focused: Id,
    mounted: std::collections::BTreeSet<Id>,
    next_id: Id,
    resizing: Option<workspace::Resize>,
    drop_target: Option<(Id, layout::Placement)>,
    searching: bool,
    search: Entity<InputState>,
    panel: Option<Panel>,
    /// Each provider's models, as last read.
    lists: BTreeMap<&'static str, Listing>,
    /// Narrows the model list.
    filter: Entity<InputState>,
    editor: Option<Editor>,
    /// The agent editor is in place of the chat.
    editing: bool,
}

struct Startup {
    home: Home,
    options: ChatOptions,
    store: Arc<Chats>,
    workspaces: Vec<Workspace>,
    chats: Vec<Chat>,
    unreadable: usize,
    active: usize,
    explicit: bool,
}
impl Startup {
    fn load(
        home: Home,
        mut options: ChatOptions,
        chat: Option<String>,
        store: Chats,
    ) -> Result<Self> {
        let store = Arc::new(store);
        options.workspace = match &chat {
            Some(id) => store.binding(id)?.facts.workspace,
            None => options.workspace_path()?,
        };
        let (workspaces, mut chats, unreadable) = sidebar::load(&store, &options.workspace)?;
        let explicit = chat.is_some();
        let active = match chat {
            Some(id) => chats
                .iter()
                .position(|c| c.id == id)
                .ok_or("unknown chat")?,
            None => sidebar::draft(&mut chats, 0, options.clone()),
        };
        chats[active].prepare(&home);
        if chats[active].options.is_none() {
            chats[active].load(&store)?;
            chats[active].refresh(&store)?;
        }

        Ok(Self {
            home,
            options,
            store,
            workspaces,
            chats,
            unreadable,
            active,
            explicit,
        })
    }
    fn mount(self, window: &mut Window, cx: &mut Context<Desktop>) -> Desktop {
        let Self {
            home,
            options,
            store,
            workspaces,
            chats,
            unreadable,
            active,
            explicit,
        } = self;
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search chats and runs"));
        cx.subscribe_in(
            &search,
            window,
            |this: &mut Desktop, _, event: &InputEvent, w, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && let Some(&index) = this.results(cx).first()
                {
                    this.select(index, w, cx)
                }
                cx.notify();
            },
        )
        .detach();
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Find a model"));
        cx.subscribe(&filter, |_: &mut Desktop, _, _: &InputEvent, cx| {
            cx.notify();
        })
        .detach();
        let mut desktop = Desktop {
            #[cfg(windows)]
            browser: browser::Host::connect(window, cx),
            tabs: BTreeMap::new(),
            layout: Layout::default(),
            focused: 0,
            mounted: Default::default(),
            next_id: 0,
            resizing: None,
            drop_target: None,
            searching: false,
            search,
            history: History::default(),
            show_archived: false,
            sidebar_width: None,
            home,
            options,
            store,
            workspaces,
            chats,
            unreadable,
            active,
            panel: None,
            lists: BTreeMap::new(),
            filter,
            editor: None,
            editing: false,
        };
        desktop.init_tabs(explicit.then_some(active), window, cx);

        desktop
    }
}

pub(super) fn open(
    home: Home,
    options: ChatOptions,
    chat: Option<String>,
    store: Chats,
) -> Result<()> {
    let startup_view = Startup::load(home, options, chat, store)?;
    let failure = Rc::new(RefCell::new(None));
    let startup = failure.clone();
    Application::new()
        .with_assets(gpui_component_assets::Assets)
        .run(move |cx| {
            gpui_component::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            let theme = Theme::global_mut(cx);
            theme.font_family = theme.mono_font_family.clone();
            theme.colors.background = rgb(view::SURFACE).into();
            theme.colors.foreground = rgb(view::TEXT).into();
            theme.colors.muted_foreground = rgb(view::MUTED).into();
            theme.colors.border = rgb(view::LINE).into();
            theme.colors.accent = rgb(view::HOVER).into();
            theme.colors.primary = rgb(0xe5e5e5).into();
            theme.colors.primary_foreground = rgb(view::SURFACE).into();
            theme.colors.primary_hover = rgb(0xffffff).into();
            theme.colors.primary_active = rgb(0xc9c9c9).into();
            cx.bind_keys(shortcuts());
            let bounds = Bounds::centered(None, size(px(1140.), px(780.)), cx);
            let result = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Syzygy".into()),
                        ..TitleBar::title_bar_options()
                    }),
                    window_min_size: Some(size(px(620.), px(440.))),
                    ..Default::default()
                },
                move |window, cx| {
                    let desktop = cx.new(|cx| {
                        let desktop = startup_view.mount(window, cx);
                        desktop.watch(window, cx);
                        desktop
                    });
                    cx.new(|cx| Root::new(desktop, window, cx))
                },
            );
            if let Err(error) = result {
                *startup.borrow_mut() = Some(error.to_string());
                cx.quit();
            } else {
                cx.on_window_closed(|cx| {
                    if cx.windows().is_empty() {
                        cx.quit();
                    }
                })
                .detach();
                cx.activate(true);
            }
        });
    match failure.take() {
        Some(error) => Err(error.into()),
        None => Ok(()),
    }
}

impl Desktop {
    fn new_chat(&mut self, _: &NewChat, window: &mut Window, cx: &mut Context<Self>) {
        self.new_in(self.chats[self.active].workspace, window, cx);
    }

    fn new_in(&mut self, workspace: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.workspaces[workspace].collapsed = false;
        let mut options = self.options.clone();
        options.workspace = self.workspaces[workspace].path.clone();
        let index = self.chats.len();
        self.chats.push(Chat::draft(workspace, options));
        self.select(index, window, cx);
    }

    /// Close what lies over the chat.
    fn dismiss(&mut self, _: &Dismiss, window: &mut Window, cx: &mut Context<Self>) {
        if self.searching {
            self.searching = false;
            self.focus_input(window, cx);
            cx.notify()
        } else if self.panel.is_some() {
            self.close_panel(window, cx);
        } else if self.editing {
            self.editing = false;
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    /// Send the composed message. While a turn runs, the message steers it:
    /// the running request ends at its next boundary and the turn goes on
    /// with the new message. Without a message, resume unfinished work.
    fn send(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_tab(id, cx);
        let tab = &self.tabs[&id];
        let mut text = tab.input.read(cx).value().to_string();
        let destination = self.destination(id);
        if tab
            .draft_target
            .as_ref()
            .is_some_and(|old| *old != destination)
        {
            return;
        }
        let index = match destination {
            Destination::Chat(i) => i,
            Destination::Agent(i) => {
                if !text.trim().is_empty() {
                    self.steer_agent(i, text, window, cx)
                }
                return;
            }
            Destination::Run(i) => {
                if text.trim().is_empty() {
                    return;
                }
                let result = self.store.engine().steer_workflow(
                    &self.chats[i].id,
                    runtime::engine::Steering {
                        id: Uuid::new_v4().to_string(),
                        text,
                        data: Value::Null,
                        actor: Some("operator".into()),
                    },
                );
                match result {
                    Ok(_) => {
                        self.set_input(String::new(), window, cx);
                        self.chats[i].error = None;
                    }
                    Err(e) => self.chats[i].error = Some(e.to_string()),
                }
                cx.notify();
                return;
            }
            Destination::Parent(i, name) => {
                if text.trim().is_empty() || self.chats[i].agent || self.chats[i].workflow.is_some()
                {
                    return;
                }
                text = format!("Regarding {name} ({}):\n{text}", self.chats[self.active].id);
                i
            }
        };
        let chat = &mut self.chats[index];
        if chat.configuring || (chat.busy && chat.options.is_some()) || chat.removed {
            return;
        }
        if chat.busy {
            if !text.trim().is_empty() {
                let id = Uuid::new_v4().to_string();
                let sent = self.store.engine().send(&chat.id, &id, &text, Value::Null);
                match sent
                    .map_err(|e| e.to_string())
                    .and_then(|_| chat.refresh(&self.store).map_err(|e| e.to_string()))
                {
                    Ok(()) => {
                        self.set_input(String::new(), window, cx);
                    }
                    Err(error) => chat.error = Some(error),
                }
            }
            cx.notify();
            return;
        }
        let prompt = if text.trim().is_empty() {
            if !chat.resumable {
                return;
            }
            None
        } else {
            Some((Uuid::new_v4().to_string(), text))
        };
        self.start(index, prompt, window, cx);
    }

    /// Stop the running turn. A pending approval is denied so the turn can end.
    fn stop(&mut self, index: usize, cx: &mut Context<Self>) {
        let chat = &mut self.chats[index];
        if chat.busy && !chat.stopping {
            match self.store.stop(&chat.id) {
                Ok(()) => {
                    chat.stopping = true;
                    for (_, answer) in chat.approvals.drain(..) {
                        let _ = answer.send(false);
                    }
                }
                Err(error) => chat.error = Some(error.to_string()),
            }
        }
        cx.notify();
    }

    fn start(
        &mut self,
        index: usize,
        prompt: Option<(String, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chat = &mut self.chats[index];
        chat.error = None;
        chat.busy = true;
        chat.stopping = false;
        // A new message runs at once; resuming may first wait for a
        // continuation the transcript already shows.
        if prompt.is_some() {
            chat.transcript.retry = None;
        }
        chat.submitted = prompt.as_ref().map(|(id, _)| {
            (
                id.clone(),
                self.focused,
                self.tabs[&self.focused].input.read(cx).value().to_string(),
            )
        });
        let request = Request {
            chats: Arc::clone(&self.store),
            home: self.home.clone(),
            chat: chat.id.clone(),
            draft: chat
                .options
                .clone()
                .map(|options| (options, chat.config.clone())),
            prompt,
        };
        let (updates, receiver) = async_channel::unbounded();
        let worker = std::thread::Builder::new()
            .name("syzygy-turn".into())
            .spawn(move || {
                let result = request.run(&updates).map_err(|e| e.to_string());
                let _ = updates.send_blocking(Update::Finished(result));
            });
        if let Err(error) = worker {
            chat.busy = false;
            chat.submitted = None;
            chat.error = Some(error.to_string());
            cx.notify();
            return;
        }
        for tab in self.tabs.values_mut().filter(|t| t.page.index == index) {
            tab.jumped_to = None;
        }
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(first) = receiver.recv().await {
                if this
                    .update_in(cx, |this, window, cx| {
                        let follow = this.following();
                        // Bound each UI update, even with a producer that never pauses.
                        for event in std::iter::once(first)
                            .chain(std::iter::from_fn(|| receiver.try_recv().ok()))
                            .take(512)
                        {
                            this.receive(index, event, window, cx);
                        }
                        this.follow(&follow);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
                // Deliver the first fragment immediately, then coalesce bursts
                // into one redraw per frame instead of repainting per token.
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(16))
                    .await;
            }
        })
        .detach();
        if self.active == index {
            self.tabs[&self.focused].scroll_to_bottom()
        }
        cx.notify();
    }

    fn receive(
        &mut self,
        index: usize,
        event: Update,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chat = &mut self.chats[index];
        match event {
            Update::Created => {
                chat.options = None;
                if let Err(error) = chat.load(&self.store) {
                    chat.error = Some(error.to_string());
                }
                self.save_layout();
            }
            Update::Changed(id) if id != chat.id => {
                let find = |chats: &[Chat]| chats.iter().position(|chat| chat.id == id);
                let mut agent = find(&self.chats);
                if agent.is_none() && sidebar::sync_children(&self.store, &mut self.chats).is_ok() {
                    agent = find(&self.chats);
                }

                if let Some(agent) = agent.filter(|agent| self.showing(*agent)) {
                    let agent = &mut self.chats[agent];
                    if let Err(error) = agent.refresh(&self.store) {
                        agent.error = Some(error.to_string());
                    }
                }
            }
            Update::Changed(_) | Update::Committed(_) => {
                match event {
                    Update::Committed(event) if event.position <= chat.transcript.position + 1 => {
                        chat.apply_event(&event);
                    }
                    _ => {
                        // Recovery, startup, or an external writer filled a gap.
                        if let Err(error) = chat.refresh(&self.store) {
                            chat.error = Some(error.to_string());
                        }
                    }
                }
                if let Some((message, _, _)) = &chat.submitted
                    && chat.transcript.turns.iter().any(|turn| turn.id == *message)
                {
                    let (_, id, sent) = chat.submitted.take().unwrap();
                    self.clear_sent(id, &sent, window, cx);
                }
            }
            Update::Output(delta) => {
                chat.transcript.retry = None;
                if let Some(turn) = chat
                    .transcript
                    .streaming()
                    .filter(|turn| turn.summary.is_none())
                {
                    match delta.channel {
                        OutputChannel::Text => turn.partial.push_str(&delta.text),
                        OutputChannel::Reasoning => turn.thinking.push_str(&delta.text),
                    }
                }
            }
            Update::Approval { preview, answer } => chat.approvals.push_back((preview, answer)),
            Update::Finished(result) => {
                chat.busy = false;
                chat.stopping = false;
                chat.approvals.clear();
                chat.submitted = None;
                let refreshed = if chat.options.is_none() {
                    chat.refresh(&self.store).map_err(|e| e.to_string())
                } else {
                    Ok(())
                };
                chat.transcript.retry = None;
                chat.error = match (result, refreshed) {
                    (Err(error), _) | (_, Err(error)) => Some(error),
                    (Ok(Finish::Done), Ok(())) => None,
                    (Ok(Finish::Paused), Ok(())) => Some(PAUSED.into()),
                    (Ok(Finish::Blocked(reason)), Ok(())) => Some(blocked_message(&reason)),
                    (Ok(Finish::Failed(reason)), Ok(())) => Some(reason),
                };
                let resume = chat.error.is_none() && chat.resumable;
                if let Err(error) = sidebar::sync_children(&self.store, &mut self.chats) {
                    self.chats[index]
                        .error
                        .get_or_insert_with(|| error.to_string());
                }
                // A message sent as the run ended still needs a turn.
                if resume {
                    self.start(index, None, window, cx);
                }
            }
        }
    }
}

#[cfg(all(test, feature = "desktop-tests"))]
#[path = "../../tests/unit/workspace.rs"]
mod workspace_tests;
