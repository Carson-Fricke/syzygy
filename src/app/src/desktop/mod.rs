//! GPUI host for the same conversations and provider bindings as the CLI.
mod composer;
mod context_usage;
mod sidebar;
mod transcript;
mod turn_selector;
mod view;
mod worker;

use super::{
    AccountStore, ChatOptions, DEFAULT_AGENT, Result,
    chats::{Chats, Finish, PAUSED, blocked_message},
};
use gpui::{prelude::*, *};
use gpui_component::{
    Root, Theme, ThemeMode, TitleBar,
    input::{Enter, InputEvent, InputState},
};
use runtime::{
    contracts::OutputChannel,
    engine::{Action, Control},
};
use serde_json::Value;
use sidebar::Workspace;
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, mpsc},
};
use transcript::{Transcript, preview};
use turn_selector::TurnSelector;
use uuid::Uuid;
use worker::{Request, Update};

actions!(syzygy, [SendPrompt, NewChat]);

fn shortcuts() -> [KeyBinding; 4] {
    [
        KeyBinding::new("enter", SendPrompt, Some("Syzygy > Input")),
        KeyBinding::new(
            "shift-enter",
            Enter { secondary: false },
            Some("Syzygy > Input"),
        ),
        KeyBinding::new("secondary-enter", SendPrompt, Some("Syzygy > Input")),
        KeyBinding::new("secondary-n", NewChat, Some("Syzygy")),
    ]
}

#[derive(Default)]
struct Chat {
    workspace: usize,
    parent: Option<usize>,
    children: Vec<usize>,
    expanded: bool,
    /// A draft owns its selections until the first message binds the chat.
    options: Option<ChatOptions>,
    id: String,
    title: String,
    profile: String,
    model: Option<String>,
    transcript: Transcript,
    draft: String,
    busy: bool,
    stopping: bool,
    /// A run can continue the chat without a new message.
    resumable: bool,
    /// The id of the message a starting run sends first.
    submitted: Option<String>,
    approval: Option<(String, mpsc::Sender<bool>)>,
    error: Option<String>,
}

impl Chat {
    fn resolve_draft_model(&mut self, accounts: &AccountStore) {
        if let Some(options) = &self.options {
            // A missing catalog uses model discovery on first send. Never
            // make network requests just to paint the context meter.
            self.model = options
                .profile(accounts.directory(), || Ok(Vec::new()))
                .ok()
                .map(|profile| profile.model);
        }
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

    fn agent_label(&self) -> &str {
        match &self.options {
            Some(options) => options
                .model
                .as_deref()
                .or(options.agent.as_deref())
                .unwrap_or(DEFAULT_AGENT),
            None => &self.profile,
        }
    }

    /// Apply what landed in the chat's log since the transcript last looked.
    /// While no run is going, also look whether one could continue the chat.
    fn refresh(&mut self, chats: &Chats) -> Result<()> {
        self.transcript.usage.model(self.model.as_deref());
        let untitled = self.transcript.turns.is_empty();
        for event in chats.events(&self.id, self.transcript.position)? {
            self.transcript.apply(&event);
        }
        if self.parent.is_some() {
            self.profile = chats
                .engine()
                .agent(&self.id)?
                .status
                .as_str()
                .replace('_', " ");
            return Ok(());
        }
        if untitled && let Some(first) = self.transcript.turns.first() {
            self.title = preview(&first.prompt);
        }
        if !self.busy {
            self.resumable = chats.resumable(&self.id)?;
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
    sidebar_width: Option<Pixels>,
    sidebar_drag: Option<sidebar::ResizeSidebar>,
    accounts: AccountStore,
    options: ChatOptions,
    store: Arc<Chats>,
    workspaces: Vec<Workspace>,
    chats: Vec<Chat>,
    active: usize,
    input: Entity<InputState>,
    draft_tokens: usize,
    scroll: ScrollHandle,
    jumped_to: Option<usize>,
    selector: Entity<TurnSelector>,
}

pub(super) fn open(
    accounts: AccountStore,
    mut options: ChatOptions,
    chat: Option<String>,
    store: Chats,
) -> Result<()> {
    let store = Arc::new(store);
    options.workspace = match &chat {
        Some(id) => store.binding(id)?.workspace,
        None => options.workspace_path()?,
    };
    let (workspaces, mut chats) = sidebar::load(&store, &options.workspace)?;
    let active = match chat {
        Some(id) => chats
            .iter()
            .position(|c| c.id == id)
            .ok_or("unknown chat")?,
        None => sidebar::draft(&mut chats, 0, options.clone()),
    };
    chats[active].resolve_draft_model(&accounts);
    if chats[active].options.is_none() {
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
                        let parent = cx.weak_entity();
                        let selector = cx.new(|cx| TurnSelector::new(parent, window, cx));
                        Desktop {
                            history: History::default(),
                            sidebar_width: None,
                            sidebar_drag: None,
                            selector,
                            accounts,
                            options,
                            store,
                            workspaces,
                            chats,
                            active,
                            input,
                            draft_tokens: 0,
                            scroll,
                            jumped_to: None,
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
        self.chats[self.active].draft = self.input.read(cx).value().to_string();
        self.workspaces[self.chats[index].workspace].collapsed = false;
        let mut ancestor = self.chats[index].parent;
        while let Some(parent) = ancestor {
            self.chats[parent].expanded = true;
            ancestor = self.chats[parent].parent;
        }
        self.active = index;
        let chat = &mut self.chats[index];
        chat.resolve_draft_model(&self.accounts);
        if chat.options.is_none()
            && !chat.busy
            && let Err(error) = chat.refresh(&self.store)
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

    /// Send the composed message. While a turn runs, the message steers it:
    /// the running request ends at its next boundary and the turn goes on
    /// with the new message. Without a message, resume unfinished work.
    fn send(&mut self, _: &SendPrompt, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.active;
        let text = self.input.read(cx).value().to_string();
        let chat = &mut self.chats[index];
        if chat.parent.is_some() || (chat.busy && chat.options.is_some()) {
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
            match self
                .store
                .engine()
                .control(&chat.id, Control::new(Action::Stop))
            {
                Ok(()) => {
                    chat.stopping = true;
                    if let Some((_, answer)) = chat.approval.take() {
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
            accounts: self.accounts.clone(),
            chat: chat.id.clone(),
            options: chat.options.clone(),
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
            Update::Created { profile, model } => {
                chat.options = None;
                chat.profile = profile;
                chat.model = Some(model);
            }
            Update::Changed => {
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
            Update::Approval { preview, answer } => chat.approval = Some((preview, answer)),
            Update::Finished(result) => {
                chat.busy = false;
                chat.stopping = false;
                chat.approval = None;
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
