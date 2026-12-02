//! GPUI host for the same conversations and provider bindings as the CLI.
mod composer;
mod transcript;
mod turn_selector;
mod view;
mod worker;

use super::{
    AccountStore, ChatOptions, DEFAULT_AGENT, Result,
    chats::{Chats, Finish, PAUSED},
    open_chats,
};
use gpui::{prelude::*, *};
use gpui_component::{
    Root, Theme, ThemeMode,
    input::{InputEvent, InputState},
};
use runtime::{
    contracts::OutputChannel,
    engine::{Action, Control},
};
use serde_json::Value;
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

struct Chat {
    id: String,
    title: String,
    profile: String,
    saved: bool,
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
    fn draft(options: &ChatOptions) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            title: "New chat".into(),
            profile: options
                .model
                .clone()
                .or_else(|| options.agent.clone())
                .unwrap_or_else(|| DEFAULT_AGENT.into()),
            saved: false,
            transcript: Transcript::default(),
            draft: String::new(),
            busy: false,
            stopping: false,
            resumable: false,
            submitted: None,
            approval: None,
            error: None,
        }
    }

    /// Apply what landed in the chat's log since the transcript last looked.
    /// While no run is going, also look whether one could continue the chat.
    fn refresh(&mut self, chats: &Chats) -> Result<()> {
        let untitled = self.transcript.turns.is_empty();
        for entry in chats.entries(&self.id, self.transcript.position)? {
            self.transcript.apply(&entry);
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

struct Desktop {
    accounts: AccountStore,
    options: ChatOptions,
    store: Arc<Chats>,
    workspace: String,
    chats: Vec<Chat>,
    active: usize,
    input: Entity<InputState>,
    scroll: ScrollHandle,
    jumped_to: Option<usize>,
    selector: Entity<TurnSelector>,
}

pub(super) fn open(
    accounts: AccountStore,
    mut options: ChatOptions,
    chat: Option<String>,
) -> Result<()> {
    let store = Arc::new(open_chats()?);
    options.workspace = match &chat {
        Some(id) => store.binding(id)?.workspace,
        None => options.workspace_path()?,
    };
    let workspace = options
        .workspace
        .file_name()
        .unwrap_or(options.workspace.as_os_str())
        .to_string_lossy()
        .into_owned();
    let mut chats = Vec::new();
    for (id, binding) in store.list()? {
        if binding.workspace != options.workspace {
            continue;
        }
        let title = store
            .opening(&id)?
            .map_or_else(|| "Untitled chat".into(), |text| preview(&text));
        chats.push(Chat {
            id,
            title,
            profile: binding.model,
            saved: true,
            ..Chat::draft(&options)
        });
    }
    chats.sort_by(|a, b| a.title.cmp(&b.title));
    let active = match chat {
        Some(id) => chats
            .iter()
            .position(|c| c.id == id)
            .ok_or("unknown chat")?,
        None => {
            chats.push(Chat::draft(&options));
            chats.len() - 1
        }
    };
    if chats[active].saved {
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
            cx.bind_keys([
                KeyBinding::new("secondary-enter", SendPrompt, Some("Input")),
                KeyBinding::new("secondary-n", NewChat, Some("Syzygy")),
            ]);
            let bounds = Bounds::centered(None, size(px(1140.), px(780.)), cx);
            let result = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Syzygy".into()),
                        ..Default::default()
                    }),
                    window_min_size: Some(size(px(620.), px(440.))),
                    ..Default::default()
                },
                move |window, cx| {
                    let desktop = cx.new(|cx| {
                        let input = cx.new(|cx| {
                            InputState::new(window, cx)
                                .auto_grow(2, 6)
                                .placeholder("Message Syzygy…")
                        });
                        input.update(cx, |state, cx| state.focus(window, cx));
                        cx.subscribe(&input, |_: &mut Desktop, _, event: &InputEvent, cx| {
                            if matches!(event, InputEvent::Change) {
                                cx.notify();
                            }
                        })
                        .detach();
                        let scroll = ScrollHandle::new();
                        scroll.scroll_to_bottom();
                        let parent = cx.weak_entity();
                        let selector = cx.new(|cx| TurnSelector::new(parent, window, cx));
                        Desktop {
                            selector,
                            accounts,
                            options,
                            store,
                            workspace,
                            chats,
                            active,
                            input,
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
    fn set_input(&self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.input
            .update(cx, |input, cx| input.set_value(text, window, cx));
    }

    fn select(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.chats[self.active].draft = self.input.read(cx).value().to_string();
        self.active = index;
        let chat = &mut self.chats[index];
        if chat.saved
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
        let index = self
            .chats
            .iter()
            .position(|c| !c.saved && !c.busy)
            .unwrap_or_else(|| {
                self.chats.push(Chat::draft(&self.options));
                self.chats.len() - 1
            });
        self.select(index, window, cx);
    }

    /// Send the composed message. While a turn runs, the message steers it:
    /// the running request ends at its next boundary and the turn goes on
    /// with the new message. Without a message, resume unfinished work.
    fn send(&mut self, _: &SendPrompt, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.active;
        let text = self.input.read(cx).value().to_string();
        let chat = &mut self.chats[index];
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
            options: (!chat.saved).then(|| self.options.clone()),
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
            Update::Created { profile } => {
                chat.saved = true;
                chat.profile = profile;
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
                let refreshed = if chat.saved {
                    chat.refresh(&self.store).map_err(|e| e.to_string())
                } else {
                    Ok(())
                };
                chat.transcript.retry = None;
                chat.error = match (result, refreshed) {
                    (Err(error), _) | (_, Err(error)) => Some(error),
                    (Ok(Finish::Done), Ok(())) => None,
                    (Ok(Finish::Paused), Ok(())) => Some(PAUSED.into()),
                    (Ok(Finish::Blocked(reason)), Ok(())) => Some(format!(
                        "The provider rejected the request: {reason}. Send a new message to continue."
                    )),
                    (Ok(Finish::Failed(reason)), Ok(())) => Some(reason),
                };
                // A message sent as the run ended still needs a turn.
                if chat.error.is_none() && chat.resumable {
                    self.start(index, None, window, cx);
                }
            }
        }
    }
}
