//! Chat settings are previewed locally. Apply uses the normal chat edit and
//! confirmation path once, regardless of how many pages the user visited.
mod choices;
mod layout;
mod usage;
pub(super) use usage::Reports;

use super::motion::{Button, HoverExt};
use super::{
    Desktop,
    options::{self, Choice},
    view::{HOVER, LINE, MUTED, PANEL, TEXT, icon, label, row, stack},
};
use crate::{
    catalog::Agents,
    providers,
    settings::{self, Edit, Plan, plan},
};
use gpui::{prelude::*, *};
use gpui_component::{
    IconName, Sizable, WindowExt, button::ButtonVariants, dialog::DialogButtonProps, input::Input,
};
use runtime::{contracts::model::ServedModel, engine::configuration::*};
use std::rc::Rc;
use syzygy_app_definitions::agents::{self, Agent};

const SHOWN: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Settings,
    Agents,
    Models,
    Harness,
    Permissions,
    Tools,
    Context,
    Compaction,
    Usage,
}
impl Page {
    fn title(self) -> &'static str {
        match self {
            Self::Settings => "Chat settings",
            Self::Agents => "Agent",
            Self::Models => "Model",
            Self::Harness => "Harness",
            Self::Permissions => "Permissions",
            Self::Tools => "Tools",
            Self::Context => "Context window",
            Self::Compaction => "Compaction setting",
            Self::Usage => "Context usage",
        }
    }

    fn fields(self) -> &'static [Field] {
        match self {
            Self::Models => &[Field::Provider, Field::Model],
            Self::Harness => &[Field::Harness],
            Self::Permissions => &[Field::Permissions],
            Self::Tools => &[Field::Capabilities, Field::ProviderTools, Field::Tools],
            Self::Context => &[Field::Context],
            Self::Compaction => &[Field::Compaction, Field::Threshold],
            _ => &[],
        }
    }

    fn filter(self) -> Option<&'static str> {
        match self {
            Self::Models => Some("Search models…"),
            Self::Tools => Some("Search tools…"),
            _ => None,
        }
    }
}

pub(super) struct Panel {
    page: Page,
    usage: usage::Inspector,
    focus: FocusHandle,
    agents: Result<crate::catalog::AgentChoices, String>,
    draft: AgentConfig,
    provider: String,
    served: Option<ServedModel>,
    edits: Vec<Edit>,
    error: Option<String>,
}

impl Panel {
    fn served<'a>(&'a self, desktop: &'a Desktop) -> Option<&'a ServedModel> {
        self.served.as_ref().or_else(|| {
            let Listing::Ready(models) = desktop.lists.get(self.provider.as_str())? else {
                return None;
            };
            models.iter().find(|m| m.id == *self.draft.model())
        })
    }

    fn stage(&mut self, edits: Vec<Edit>, desktop: &Desktop) -> crate::Result<()> {
        let chat = &desktop.chats[desktop.active];
        let base = chat.provider();
        let mut next = self.draft.clone();
        for edit in &edits {
            next = edit.clone().apply(&next, &base)?;
        }
        let provider = settings::provider(&next, &base)?;
        if provider != self.provider || next.model() != self.draft.model() {
            self.served = if provider == base && *next.model() == *chat.shown().model() {
                chat.served.clone()
            } else {
                providers::known(&provider, next.model(), &desktop.home.accounts)
            };
        }
        if matches!(edits.first(), Some(Edit::Agent(_))) {
            self.edits.clear();
        }
        self.provider = provider;
        self.draft = next;
        self.edits.extend(edits);
        Ok(())
    }
}

/// The models of one provider, as far as they are known.
pub(super) enum Listing {
    Loading,
    Ready(Vec<ServedModel>),
    Failed(String),
}

/// One setting's name over its choices.
pub(super) fn field(name: &'static str, body: impl IntoElement) -> Div {
    stack().gap_1().child(label(name, MUTED)).child(body)
}

/// Choices side by side, wrapping onto more lines.
pub(super) fn chips<T: Clone + 'static>(
    id: &'static str,
    choices: Vec<Choice<T>>,
    cx: &mut Context<Desktop>,
    pick: impl Fn(&mut Desktop, usize, T, &mut Window, &mut Context<Desktop>) + Clone + 'static,
) -> Div {
    let mut chips = row().flex_wrap().gap_1();
    for (i, choice) in choices.into_iter().enumerate() {
        let (value, pick) = (choice.value, pick.clone());
        let (text, edge, fill) = if choice.selected {
            (TEXT, MUTED, 0x3a3a3a)
        } else {
            (0xcacaca, LINE, PANEL)
        };
        chips = chips.child(
            row()
                .id((id, i))
                .h(px(24.))
                .px_2()
                .rounded_md()
                .border_1()
                .bg(rgb(fill))
                .cursor_pointer()
                .hover_edge(edge, MUTED)
                .on_click(cx.listener(move |this, _, window, cx| {
                    pick(this, i, value.clone(), window, cx);
                }))
                .child(label(choice.label, text)),
        );
    }
    chips
}

impl Desktop {
    pub(super) fn open_panel(&mut self, usage: bool, window: &mut Window, cx: &mut Context<Self>) {
        let chat = &self.chats[self.pane_index(self.focused)];
        let focus = cx.focus_handle();
        window.focus(&focus);
        self.panel = Some(Panel {
            page: if usage { Page::Usage } else { Page::Settings },
            usage: usage::Inspector::new(usage.then_some(chat), &self.home.accounts),
            focus,
            agents: Agents::available(&self.home).map_err(|err| err.to_string()),
            draft: chat.shown(),
            provider: chat.provider(),
            served: chat.served.clone(),
            edits: vec![],
            error: None,
        });
        if usage {
            self.inspect_providers(cx);
        }
        cx.notify();
    }

    pub(super) fn preview(&self, id: usize) -> (AgentConfig, Option<&ServedModel>) {
        if id == self.focused
            && let Some(panel) = &self.panel
        {
            return (panel.draft.clone(), panel.served(self));
        }
        let chat = &self.chats[self.pane_index(id)];
        (chat.shown(), chat.served.as_ref())
    }

    pub(super) fn back_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel.as_ref().is_some_and(|p| p.page == Page::Usage) {
            self.close_panel(window, cx);
            return;
        }
        if self
            .panel
            .as_ref()
            .is_some_and(|p| p.page != Page::Settings)
        {
            self.show_page(Page::Settings, window, cx);
        } else {
            self.close_panel(window, cx);
        }
    }

    fn show_page(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.panel else { return };
        panel.page = page;
        panel.error = None;
        if let Some(placeholder) = page.filter() {
            self.filter.update(cx, |state, cx| {
                state.set_value("", window, cx);
                state.set_placeholder(placeholder, window, cx);
                state.focus(window, cx);
            });
        } else {
            window.focus(&panel.focus);
        }
        if page == Page::Models {
            self.list_models(window, cx);
        }
        cx.notify();
    }

    fn stage(&mut self, edits: Vec<Edit>, done: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut panel) = self.panel.take() else {
            return;
        };
        panel.error = panel.stage(edits, self).err().map(|err| err.to_string());
        let back = done && panel.error.is_none();
        self.panel = Some(panel);
        if back {
            self.show_page(Page::Settings, window, cx);
        }
        cx.notify();
    }

    fn apply_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.panel.take() else {
            return;
        };
        self.focus_input(window, cx);
        if !panel.edits.is_empty() && panel.draft != self.chats[self.active].shown() {
            self.edit(panel.edits, window, cx);
        }
        cx.notify();
    }

    fn dismiss_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.panel else { return };
        let chat = &self.chats[self.active];
        if panel.edits.is_empty() || panel.draft == chat.shown() {
            self.close_panel(window, cx);
        } else if chat.options.is_some() && matches!(panel.edits.as_slice(), [Edit::Agent(_)]) {
            // A single agent pick on a new draft has no settings to confirm.
            self.apply_panel(window, cx);
        } else {
            panel.page = Page::Settings;
            panel.error =
                Some("Choose Apply to keep your changes or Cancel to discard them.".into());
            cx.notify();
        }
    }

    pub(super) fn close_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.panel = None;
        self.focus_input(window, cx);
        cx.notify();
    }

    /// Read each provider's models in the background, keeping the last lists
    /// on screen meanwhile.
    pub(super) fn list_models(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Another window may have changed the favorites.
        if let Ok(prefs) = self.home.preferences() {
            self.settings_page.prefs = prefs;
        }
        for provider in providers::names() {
            self.list_provider_models(provider, window, cx);
        }
    }

    pub(super) fn list_provider_models(
        &mut self,
        provider: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let known = self.lists.get(&provider);
        if matches!(known, Some(Listing::Loading)) {
            return;
        }
        if !matches!(known, Some(Listing::Ready(_))) {
            self.lists.insert(provider, Listing::Loading);
        }
        let home = self.home.clone();
        let task = cx.background_executor().spawn(async move {
            let account = home.account(provider).ok();
            (account, providers::models(provider, &home.accounts))
        });
        cx.spawn_in(window, async move |this, cx| {
            let (account, result) = task.await;
            let listed = match result {
                Ok(models) => Listing::Ready(models),
                Err(error) => Listing::Failed(error.to_string()),
            };
            let _ = this.update(cx, |this, cx| {
                if this.home.account(provider).ok() != account {
                    return;
                }
                this.lists.insert(provider, listed);
                let home = this.home.clone();
                this.chats[this.active].prepare(&home);
                cx.notify();
            });
        })
        .detach();
    }

    /// Change the open chat's settings. A saved chat asks first when its next
    /// message would cost its context again.
    fn edit(&mut self, edits: Vec<Edit>, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.active;
        let chat = &mut self.chats[index];
        if !chat.can_edit_settings() {
            return;
        }
        chat.error = None;
        cx.notify();
        if chat.options.is_some() {
            if let Err(error) = chat.redraft(edits, &self.home) {
                chat.error = Some(error.to_string());
            }
            return;
        }
        chat.configuring = true;
        let tokens = chat.transcript.usage.breakdown(0).iter().sum();
        let (store, home, id) = (self.store.clone(), self.home.clone(), chat.id.clone());
        let task = cx.background_executor().spawn(async move {
            plan(&store, &home, &id, edits).map_err(|error| error.to_string())
        });
        cx.spawn_in(window, async move |this, cx| {
            let planned = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.chats[index].configuring = false;
                match planned {
                    Ok(Some(plan)) => match plan.warning(tokens) {
                        Some(warning) => this.confirm(index, plan, warning, window, cx),
                        None => this.save(index, &plan),
                    },
                    Ok(None) => {}
                    Err(error) => this.chats[index].error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn confirm(
        &mut self,
        index: usize,
        plan: Plan,
        warning: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let desktop = cx.weak_entity();
        let plan = Rc::new(plan);
        window.open_dialog(cx, move |dialog, _, _| {
            let (desktop, saving) = (desktop.clone(), plan.clone());
            let buttons = DialogButtonProps::default();
            dialog
                .title(plan.title())
                .confirm()
                .w(px(400.))
                .button_props(buttons.ok_text("Change").cancel_text("Cancel"))
                .child(div().text_size(px(13.)).child(warning.clone()))
                .on_ok(move |_, _, cx| {
                    let _ = desktop.update(cx, |this, cx| {
                        this.save(index, &saving);
                        cx.notify();
                    });
                    true
                })
        });
    }

    fn save(&mut self, index: usize, plan: &Plan) {
        let chat = &mut self.chats[index];
        chat.refresh.invalidate();
        let saved = plan
            .save(&self.store, &chat.id)
            .and_then(|()| chat.refresh(&self.store))
            .and_then(|()| chat.load(&self.store));
        if let Err(error) = saved {
            chat.error = Some(error.to_string());
        }
    }

    /// Give the open chat an agent's definition and settings.
    pub(super) fn use_agent(
        &mut self,
        name: &str,
        agent: &Agent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match agent.definition(Some(name)) {
            Ok(config) => self.edit(vec![Edit::Agent(Box::new(config))], window, cx),
            Err(error) => {
                self.chats[self.active].error = Some(error.to_string());
                cx.notify();
            }
        }
    }
}
