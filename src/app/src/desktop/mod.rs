//! GPUI host for the same SQLite conversations and provider bindings as the CLI.
mod composer;
mod transcript;
mod turn_selector;
mod view;
mod worker;

use super::{
    AccountStore, Binding, ChatOptions, DEFAULT_AGENT, Result, load_binding, open_timeline,
};
use gpui::{prelude::*, *};
use gpui_component::{
    Root, Theme, ThemeMode,
    input::{InputEvent, InputState},
};
use runtime::{
    contracts::OutputChannel,
    conversation::{Event, SqliteStore, Timeline},
};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, mpsc},
};
use transcript::{Transcript, preview};
use turn_selector::TurnSelector;
use uuid::Uuid;
use worker::{Controls, Request, Update, replay};

actions!(syzygy, [SendPrompt, NewChat]);

struct Chat {
    id: String,
    title: String,
    profile: String,
    saved: bool,
    transcript: Transcript,
    draft: String,
    busy: bool,
    /// Steers the running turn; present while the chat is busy.
    controls: Option<Arc<Controls>>,
    stopping: bool,
    retry: Option<String>,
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
            controls: None,
            stopping: false,
            retry: None,
            submitted: None,
            approval: None,
            error: None,
        }
    }

    fn pending(&self) -> bool {
        self.transcript
            .turns
            .last()
            .is_some_and(|t| t.summary.is_none())
    }
}

struct Desktop {
    accounts: AccountStore,
    options: ChatOptions,
    timeline: Timeline<SqliteStore>,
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
    let timeline = open_timeline(&accounts)?;
    options.workspace = match &chat {
        Some(id) => load_binding(&timeline, id)?.workspace,
        None => options.workspace_path()?,
    };
    let workspace = options
        .workspace
        .file_name()
        .unwrap_or(options.workspace.as_os_str())
        .to_string_lossy()
        .into_owned();
    let mut chats = Vec::new();
    for id in timeline.chats()? {
        let binding = load_binding(&timeline, &id)?;
        if binding.workspace != options.workspace {
            continue;
        }
        let title = timeline
            .events(&id, 1, 1)?
            .pop()
            .and_then(|r| match r.event {
                Event::User { text } => Some(preview(&text)),
                _ => None,
            })
            .unwrap_or_else(|| "Untitled chat".into());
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
        let item = &mut chats[active];
        replay(&timeline, &item.id, 0, |record| {
            item.transcript.apply(record)
        })?;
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
                            timeline,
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
            && let Err(error) = replay(&self.timeline, &chat.id, chat.transcript.sequence, |r| {
                chat.transcript.apply(r)
            })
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

    /// Send the composed message. While a turn runs, the message stops it at
    /// the next boundary and starts its own turn.
    fn send(&mut self, _: &SendPrompt, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.active;
        let chat = &mut self.chats[index];
        let text = self.input.read(cx).value().to_string();
        if chat.busy {
            if let Some(controls) = &chat.controls
                && !text.trim().is_empty()
            {
                let id = Uuid::new_v4().to_string();
                if controls.send(id.clone(), text) {
                    chat.submitted = Some(id);
                }
            }
            cx.notify();
            return;
        }
        let prompt = if chat.pending() {
            if let Some(turn) = chat.transcript.turns.last_mut() {
                turn.partial.clear();
                turn.thinking.clear();
            }
            None
        } else {
            if text.trim().is_empty() {
                return;
            }
            let id = Uuid::new_v4().to_string();
            chat.submitted = Some(id.clone());
            Some((id, text))
        };
        self.start(index, prompt, window, cx);
    }

    /// Stop the running turn. A pending approval is denied so the turn can end.
    fn stop(&mut self, cx: &mut Context<Self>) {
        let chat = &mut self.chats[self.active];
        if let Some(controls) = &chat.controls {
            controls.stop();
            chat.stopping = true;
            if let Some((_, answer)) = chat.approval.take() {
                let _ = answer.send(false);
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
        let controls = Arc::new(Controls::default());
        chat.controls = Some(Arc::clone(&controls));
        let request = Request {
            accounts: self.accounts.clone(),
            chat: chat.id.clone(),
            options: (!chat.saved).then(|| self.options.clone()),
            sequence: chat.transcript.sequence,
            prompt,
            controls,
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
            chat.controls = None;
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
            Update::Saved(record) => {
                chat.retry = None;
                match &record.event {
                    Event::Bound { binding } => {
                        chat.saved = true;
                        if let Ok(binding) = serde_json::from_value::<Binding>(binding.clone()) {
                            chat.profile = binding.model;
                        }
                    }
                    Event::User { text } => {
                        if chat.transcript.turns.is_empty() {
                            chat.title = preview(text);
                        }
                        if chat.submitted.as_ref() == Some(&record.turn_id) {
                            chat.draft.clear();
                            chat.submitted = None;
                            if self.active == index {
                                self.input
                                    .update(cx, |input, cx| input.set_value("", window, cx));
                            }
                        }
                    }
                    _ => {}
                }
                chat.transcript.apply(record);
            }
            Update::Output(delta) => {
                chat.retry = None;
                if let Some(turn) = chat.transcript.turns.last_mut() {
                    match delta.channel {
                        OutputChannel::Text => turn.partial.push_str(&delta.text),
                        OutputChannel::Reasoning => turn.thinking.push_str(&delta.text),
                    }
                }
            }
            Update::Retrying(status) => {
                if let Some(turn) = chat.transcript.turns.last_mut() {
                    turn.partial.clear();
                    turn.thinking.clear();
                }
                chat.retry = Some(status);
            }
            Update::Approval { preview, answer } => chat.approval = Some((preview, answer)),
            Update::Finished(result) => {
                let queued = chat
                    .controls
                    .take()
                    .and_then(|controls| controls.take_next());
                chat.busy = false;
                chat.stopping = false;
                chat.retry = None;
                chat.approval = None;
                chat.error = result.err();
                match queued.filter(|_| chat.error.is_none()) {
                    Some(prompt) => self.start(index, Some(prompt), window, cx),
                    None => chat.submitted = None,
                }
            }
        }
    }
}
