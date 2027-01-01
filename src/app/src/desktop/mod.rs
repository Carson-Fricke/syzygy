//! GPUI host for the same conversations and provider bindings as the CLI.
mod attachments;
mod attention;
mod branches;
#[cfg(windows)]
pub(crate) mod browser;
mod layout;
mod motion;
mod navigation;
mod tabs;
mod workflow;
mod workspace;
use composer::{Destination, SendMode};
use layout::{Id, Layout};
use tabs::Tab;
use workflow::Workflow;
mod composer;
pub(crate) mod context_usage;
mod editor;
mod options;
mod panel;
#[cfg(windows)]
mod power;
mod preferences;
mod refresh;
mod retry;
mod sidebar;
mod transcript;
mod turn_selector;
mod view;
mod worker;

use super::{
    ChatOptions, Result,
    catalog::Home,
    chats::{Chats, Finish, PreparedPrompt, Prompt, blocked_message},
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
        CycleSendMode,
        ApplySettings,
        OpenSettings,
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

fn shortcuts() -> [KeyBinding; 24] {
    [
        KeyBinding::new("enter", SendPrompt, Some("Composer > Input")),
        KeyBinding::new(
            "shift-enter",
            Enter { secondary: false },
            Some("Composer > Input"),
        ),
        KeyBinding::new("secondary-enter", SendPrompt, Some("Composer > Input")),
        KeyBinding::new("up", CycleSendMode, Some("SendMenu > Input")),
        KeyBinding::new("down", CycleSendMode, Some("SendMenu > Input")),
        KeyBinding::new("tab", CycleSendMode, Some("SendMenu > Input")),
        KeyBinding::new("shift-tab", CycleSendMode, Some("SendMenu > Input")),
        KeyBinding::new("secondary-\\", SplitRight, Some("Syzygy")),
        KeyBinding::new("secondary-shift-\\", SplitDown, Some("Syzygy")),
        KeyBinding::new("secondary-w", CloseTab, Some("Syzygy")),
        KeyBinding::new("secondary-k", QuickOpen, Some("Syzygy")),
        KeyBinding::new("secondary-,", OpenSettings, Some("Syzygy")),
        KeyBinding::new("secondary-1", GroupOne, Some("Syzygy")),
        KeyBinding::new("secondary-2", GroupTwo, Some("Syzygy")),
        KeyBinding::new("secondary-3", GroupThree, Some("Syzygy")),
        KeyBinding::new("ctrl-tab", NextTab, Some("Syzygy")),
        KeyBinding::new("ctrl-shift-tab", PreviousTab, Some("Syzygy")),
        KeyBinding::new("secondary-t", NewBrowser, Some("Syzygy")),
        KeyBinding::new("secondary-l", AddressBar, Some("Syzygy")),
        KeyBinding::new("secondary-n", NewChat, Some("Syzygy")),
        KeyBinding::new("secondary-enter", ApplySettings, Some("ChatSettings")),
        KeyBinding::new(
            "secondary-enter",
            ApplySettings,
            Some("ChatSettings > Input"),
        ),
        KeyBinding::new("escape", Dismiss, Some("Syzygy")),
        KeyBinding::new("escape", Dismiss, Some("Syzygy > Input")),
    ]
}

/// Displayed immediately, outside the durable transcript. Only the matching
/// input event can confirm it, even if another writer appends first.
struct Submission {
    message: String,
    prompt: String,
    tab: Id,
    draft: String,
    images: Vec<attachments::ImageSlot>,
    target: Destination,
}

/// Keep the approved message and its recoverable draft together until dispatch.
struct Outgoing {
    prompt: PreparedPrompt,
    submission: Submission,
}

#[derive(Default)]
struct Chat {
    workspace: usize,
    parent: Option<usize>,
    agent: bool,
    accepts_input: bool,
    can_configure: bool,
    /// The transcript shows, and what the chat accepts is still being read.
    checking: bool,
    fork_at: Option<u64>,
    archived: bool,
    /// Work ended unseen, or the operator marked the chat to come back to.
    unread: bool,
    /// Where the operator dragged the chat among its workspace's chats.
    rank: Option<usize>,
    removed: bool,
    children: Vec<usize>,
    expanded: bool,
    /// How a draft starts, until its first message saves the chat.
    options: Option<ChatOptions>,
    id: String,
    title: String,
    renamed: bool,
    /// A workflow's summary. Keep agent state typed for activity and usage.
    status: String,
    agent_status: Option<runtime::engine::Lifecycle>,
    /// The settings in effect. A draft has none while its account's first
    /// model is unknown.
    config: Option<AgentConfig>,
    /// The operator changed the draft's settings.
    chosen: bool,
    /// The provider that serves a saved chat.
    served_by: String,
    served: Option<ServedModel>,
    transcript: Transcript,
    refresh: refresh::Pending,
    workflow: Option<Workflow>,
    busy: bool,
    /// A settings change is being checked.
    configuring: bool,
    stopping: bool,
    starting: Option<worker::Start>,
    /// A run can continue the chat without a new message.
    resumable: bool,
    submitted: Option<Submission>,
    queued: VecDeque<Outgoing>,
    /// Failed sends whose original composer was closed or already has new text.
    unsent: VecDeque<Submission>,
    /// Actions waiting for the operator, oldest first.
    approvals: VecDeque<worker::PendingApproval>,
    error: Option<String>,
}

impl Chat {
    /// A delegate can be more restricted than the parent displaying its prompt.
    fn review_approvals(&mut self) {
        if self.approvals.is_empty() {
            return;
        }
        let Some(mode) = self
            .config
            .as_ref()
            .and_then(|c| c.values().ok())
            .map(|v| v.permissions)
        else {
            return;
        };
        self.approvals.retain(|pending| {
            if pending.owner == self.id
                && let Some(allow) = pending.kind.decision(mode)
            {
                let _ = pending.answer.send(allow);
                return false;
            }
            true
        });
    }

    fn can_edit_settings(&self) -> bool {
        !self.removed
            && !self.stopping
            && !self.configuring
            && !self.agent
            && self.workflow.is_none()
            && if self.options.is_some() {
                !self.busy // Wait for the worker to create the chat before editing its journal.
            } else {
                self.busy || self.can_configure
            }
    }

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
            let agent = options.agent(home, listed);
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
        self.show_settings(chats.settings(&self.id)?);
        Ok(())
    }

    fn show_settings(&mut self, saved: runtime::engine::configuration::Configuration) {
        self.served_by = saved.effective.resolved.binding.provider.clone();
        self.served = Some(providers::recorded(&saved.effective));
        self.config = Some(saved.config);
        self.review_approvals();
    }

    /// What the chat runs with. While a draft's model is open, the first one
    /// Codex lists stands in for it.
    fn shown(&self) -> AgentConfig {
        self.config.clone().unwrap_or_else(|| {
            crate::catalog::Agents::default()
                .primary()
                .definition(None)
                .expect("valid default chat agent")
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

    fn apply_event(&mut self, event: &runtime::engine::read::Event) {
        let before = self.transcript.turns.len();
        self.transcript.apply(event);
        self.turns_added(before, Self::event_title(event));
    }

    fn event_title(event: &runtime::engine::read::Event) -> Option<&str> {
        if let runtime::engine::read::Fact::Attributes(changes) = &event.fact {
            changes.get("title").and_then(Value::as_str)
        } else {
            None
        }
    }

    fn turns_added(&mut self, before: usize, title: Option<&str>) {
        if let Some(sent) = &self.submitted
            && self.transcript.turns[before..]
                .iter()
                .any(|turn| turn.id == sent.message)
        {
            self.submitted = None;
        }
        if let Some(title) = title {
            self.renamed = true;
            self.title = title.to_owned();
        }
        if before <= self.transcript.inherited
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
    markdown: view::MarkdownCache,
    sidebar_rows: Option<sidebar::Rows>,
    discovering: bool,
    discover_again: bool,
    recent: VecDeque<usize>,
    history: History,
    show_archived: bool,
    sidebar_width: Option<Pixels>,
    home: Home,
    options: ChatOptions,
    store: Arc<Chats>,
    workspaces: Vec<Workspace>,
    chats: Vec<Chat>,
    /// Chats whose transcript ended on screen when the operator last looked.
    reading: std::collections::BTreeSet<usize>,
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
    account_reports: panel::Reports,
    /// Each provider's models, as last read.
    lists: BTreeMap<&'static str, Listing>,
    /// Narrows model and tool choices.
    filter: Entity<InputState>,
    editor: Option<Editor>,
    settings_page: preferences::Page,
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
    resume: std::collections::BTreeSet<usize>,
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

        // Use the whole sidebar, including runs without an open tab. Nested
        // and parallel workflows share the launching chat's single driver.
        let mut resume = std::collections::BTreeSet::new();
        for i in 0..chats.len() {
            let Some(graph) = chats[i].workflow.as_ref().and_then(|w| w.graph.as_ref()) else {
                continue;
            };
            if graph.run.state != runtime::engine::RunState::Running {
                continue;
            }
            let Some(root) = chats
                .iter()
                .position(|c| c.id == graph.run.chat && !c.removed)
            else {
                continue;
            };
            if resume.contains(&root) {
                continue;
            }
            match store
                .engine()
                .workflow_resumable(&chats[i].id)
                .and_then(|due| Ok(due && store.claim_driver(&chats[root].id)?.is_some()))
            {
                Ok(true) => {
                    if let Err(error) = chats[root].load(&store) {
                        chats[root].error = Some(error.to_string());
                    } else {
                        resume.insert(root);
                    }
                }
                Ok(false) => {}
                Err(error) => chats[root].error = Some(error.to_string()),
            }
        }
        Ok(Self {
            resume,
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
            resume,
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
                    this.open_header_chat(index, false, w, cx)
                }
                cx.notify();
            },
        )
        .detach();
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Find a model"));
        cx.subscribe_in(
            &filter,
            window,
            |this: &mut Desktop, _, event: &InputEvent, w, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.choose_filtered(w, cx);
                }
                cx.notify();
            },
        )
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
            markdown: Default::default(),
            sidebar_rows: Default::default(),
            discovering: false,
            discover_again: false,
            recent: VecDeque::new(),
            show_archived: false,
            sidebar_width: None,
            home,
            options,
            store,
            workspaces,
            chats,
            reading: Default::default(),
            unreadable,
            active,
            panel: None,
            account_reports: Default::default(),
            lists: BTreeMap::new(),
            filter,
            editor: None,
            settings_page: preferences::Page::new(cx),
            editing: false,
        };
        desktop.init_tabs(explicit.then_some(active), window, cx);
        for root in resume {
            desktop.start(root, None, window, cx);
        }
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
                        #[cfg(windows)]
                        power::watch(cx);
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
            if self.settings_page.open {
                window.focus(&self.settings_page.focus);
            } else {
                self.focus_input(window, cx);
            }
            cx.notify()
        } else if self.settings_page.open {
            self.settings_back(window, cx);
        } else if self.panel.is_some() {
            self.back_panel(window, cx);
        } else if self.editing {
            self.editing = false;
            cx.notify();
        } else if !self.dismiss_send_menu(self.focused, cx) {
            cx.propagate();
        }
    }
}

#[cfg(all(test, feature = "desktop-tests"))]
#[path = "../../tests/unit/workspace.rs"]
mod workspace_tests;

pub(super) fn interactive(mut home: crate::catalog::Home) -> crate::catalog::Home {
    home.interactive = true;
    #[cfg(windows)]
    {
        home.browser = Some(browser::call);
    }
    home
}

mod execution;
