//! GPUI host for the same conversations and provider bindings as the CLI.
mod branches;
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

actions!(syzygy, [SendPrompt, NewChat, Dismiss]);

fn shortcuts() -> [KeyBinding; 6] {
    [
        KeyBinding::new("enter", SendPrompt, Some("Composer > Input")),
        KeyBinding::new(
            "shift-enter",
            Enter { secondary: false },
            Some("Composer > Input"),
        ),
        KeyBinding::new("secondary-enter", SendPrompt, Some("Composer > Input")),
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
    confirm_delete: Option<Vec<String>>,
    children: Vec<usize>,
    expanded: bool,
    /// How a draft starts, until its first message saves the chat.
    options: Option<ChatOptions>,
    id: String,
    title: String,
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
    draft: String,
    busy: bool,
    /// A settings change is being checked.
    configuring: bool,
    stopping: bool,
    /// A run can continue the chat without a new message.
    resumable: bool,
    /// The id of the message a starting run sends first.
    submitted: Option<String>,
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
        if self.transcript.position == 0 && self.fork_at.is_some() && self.transcript.inherited == 0
        {
            self.transcript.inherit(chats.inherited(&self.id)?);
            for message in chats.engine().inherited_context(&self.id)? {
                self.transcript.usage.message(&message);
            }
        }
        let untitled = self.transcript.turns.len() == self.transcript.inherited;
        for event in chats.events(&self.id, self.transcript.position)? {
            self.transcript.apply(&event);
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
        if untitled && let Some(first) = self.transcript.turns.get(self.transcript.inherited) {
            self.title = preview(&first.prompt);
        }
        Ok(())
    }
}

/// Chat indices stay stable as the sidebar discovers new conversations.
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
    sidebar_drag: Option<sidebar::ResizeSidebar>,
    home: Home,
    options: ChatOptions,
    store: Arc<Chats>,
    workspaces: Vec<Workspace>,
    chats: Vec<Chat>,
    /// Saved chats this version cannot read.
    unreadable: usize,
    active: usize,
    input: Entity<InputState>,
    draft_tokens: usize,
    scroll: ScrollHandle,
    jumped_to: Option<usize>,
    selector: Entity<TurnSelector>,
    panel: Option<Panel>,
    /// Each provider's models, as last read.
    lists: BTreeMap<&'static str, Listing>,
    /// Narrows the model list.
    filter: Entity<InputState>,
    editor: Option<Editor>,
    /// The agent editor is in place of the chat.
    editing: bool,
}

pub(super) fn open(
    home: Home,
    mut options: ChatOptions,
    chat: Option<String>,
    store: Chats,
) -> Result<()> {
    let store = Arc::new(store);
    options.workspace = match &chat {
        Some(id) => store.binding(id)?.facts.workspace,
        None => options.workspace_path()?,
    };
    let (workspaces, mut chats, unreadable) = sidebar::load(&store, &options.workspace)?;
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
                        let input = cx.new(|cx| {
                            InputState::new(window, cx)
                                .auto_grow(1, 6)
                                .placeholder("Message Syzygy…")
                        });
                        input.update(cx, |state, cx| state.focus(window, cx));
                        cx.subscribe(
                            &input,
                            |this: &mut Desktop, input, event: &InputEvent, cx| {
                                if matches!(event, InputEvent::Change) {
                                    this.draft_tokens =
                                        context_usage::tokens(&input.read(cx).value());
                                    cx.notify();
                                }
                            },
                        )
                        .detach();
                        let scroll = ScrollHandle::new();
                        scroll.scroll_to_bottom();
                        let filter =
                            cx.new(|cx| InputState::new(window, cx).placeholder("Find a model"));
                        cx.subscribe(&filter, |_: &mut Desktop, _, _: &InputEvent, cx| {
                            cx.notify();
                        })
                        .detach();
                        let parent = cx.weak_entity();
                        let selector = cx.new(|cx| TurnSelector::new(parent, window, cx));
                        Desktop {
                            history: History::default(),
                            show_archived: false,
                            sidebar_width: None,
                            sidebar_drag: None,
                            selector,
                            home,
                            options,
                            store,
                            workspaces,
                            chats,
                            unreadable,
                            active,
                            input,
                            draft_tokens: 0,
                            scroll,
                            jumped_to: None,
                            panel: None,
                            lists: BTreeMap::new(),
                            filter,
                            editor: None,
                            editing: false,
                        }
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
    fn set_input(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.draft_tokens = context_usage::tokens(&text);
        self.input
            .update(cx, |input, cx| input.set_value(text, window, cx));
    }

    fn select(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.history.visit(self.active, index);
        self.display_chat(index, window, cx);
    }

    fn navigate(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.history.step(self.active, forward) {
            self.display_chat(index, window, cx);
        }
    }

    fn display_chat(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.chats[index].removed {
            return;
        }
        self.chats[self.active].confirm_delete = None;
        self.chats[self.active].draft = self.input.read(cx).value().to_string();
        self.workspaces[self.chats[index].workspace].collapsed = false;
        let mut ancestor = self.chats[index].parent;
        while let Some(parent) = ancestor {
            self.chats[parent].expanded = true;
            ancestor = self.chats[parent].parent;
        }
        self.active = index;
        (self.panel, self.editing) = (None, false);
        let chat = &mut self.chats[index];
        chat.prepare(&self.home);
        if chat.options.is_none()
            && !chat.busy
            && let Err(error) = chat
                .load(&self.store)
                .and_then(|()| chat.refresh(&self.store))
        {
            chat.error = Some(error.to_string());
        }
        self.scroll = ScrollHandle::new();
        self.selector.update(cx, |selector, _| selector.reset());
        self.jumped_to = None;
        self.scroll.scroll_to_bottom();
        self.set_input(self.chats[index].draft.clone(), window, cx);
        self.input.update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    fn new_chat(&mut self, _: &NewChat, window: &mut Window, cx: &mut Context<Self>) {
        self.new_in(self.chats[self.active].workspace, window, cx);
    }

    fn new_in(&mut self, workspace: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.workspaces[workspace].collapsed = false;
        let mut options = self.options.clone();
        options.workspace = self.workspaces[workspace].path.clone();
        let index = sidebar::draft(&mut self.chats, workspace, options);
        self.select(index, window, cx);
    }

    /// Close what lies over the chat.
    fn dismiss(&mut self, _: &Dismiss, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel.is_some() {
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
    fn send(&mut self, _: &SendPrompt, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.active;
        let text = self.input.read(cx).value().to_string();
        let chat = &mut self.chats[index];
        let starting = chat.busy && chat.options.is_some();
        if chat.agent {
            if chat.accepts_input && !text.trim().is_empty() {
                self.steer_agent(index, text, window, cx);
            }
            return;
        }
        if chat.configuring || starting || chat.removed {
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
                        chat.draft.clear();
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
    fn stop(&mut self, cx: &mut Context<Self>) {
        let chat = &mut self.chats[self.active];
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
        chat.submitted = prompt.as_ref().map(|(id, _)| id.clone());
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
        self.jumped_to = None;
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(first) = receiver.recv().await {
                if this
                    .update_in(cx, |this, window, cx| {
                        let follow = this.active == index
                            && (this.scroll.offset().y + this.scroll.max_offset().height).abs()
                                < px(40.);
                        for event in std::iter::once(first)
                            .chain(std::iter::from_fn(|| receiver.try_recv().ok()))
                        {
                            this.receive(index, event, window, cx);
                        }
                        if follow {
                            this.scroll.scroll_to_bottom();
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        self.scroll.scroll_to_bottom();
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
            }
            Update::Changed(id) if id != chat.id => {
                let find = |chats: &[Chat]| chats.iter().position(|chat| chat.id == id);
                let mut agent = find(&self.chats);
                if agent.is_none() && sidebar::sync_children(&self.store, &mut self.chats).is_ok() {
                    agent = find(&self.chats);
                }
                // One that isn't open is read when it is selected.
                if let Some(agent) = agent.filter(|agent| *agent == self.active) {
                    let agent = &mut self.chats[agent];
                    if let Err(error) = agent.refresh(&self.store) {
                        agent.error = Some(error.to_string());
                    }
                }
            }
            Update::Changed(_) => {
                if let Err(error) = chat.refresh(&self.store) {
                    chat.error = Some(error.to_string());
                }
                let sent = chat
                    .submitted
                    .as_deref()
                    .is_some_and(|id| chat.transcript.turns.iter().any(|turn| turn.id == id));
                if sent {
                    chat.draft.clear();
                    chat.submitted = None;
                    if self.active == index {
                        self.set_input(String::new(), window, cx);
                    }
                }
            }
            Update::Output(delta) => {
                chat.transcript.retry = None;
                if let Some(turn) = chat.transcript.streaming() {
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
