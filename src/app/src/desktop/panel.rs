//! The settings panel: what the open chat runs with, changed in place.

use super::{
    Chat, Desktop,
    options::{self, Choice},
    view::{HOVER, LINE, MUTED, PANEL, TEXT, icon, label, row, stack},
};
use crate::{
    agents::{self, Agent, Agents},
    providers,
    settings::{Edit, Plan, plan},
};
use gpui::{prelude::*, *};
use gpui_component::{
    IconName, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    dialog::DialogButtonProps,
    input::Input,
    switch::Switch,
};
use runtime::{contracts::model::ServedModel, engine::configuration::*};
use std::rc::Rc;

/// The most models of one provider shown at once. Typing finds the others.
const SHOWN: usize = 40;

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Settings,
    Agents,
    Models,
}

pub(super) struct Panel {
    anchor: Point<Pixels>,
    page: Page,
    /// Also show the settings that change less often.
    more: bool,
    /// The saved agents, or why they can't be read.
    agents: Result<Agents, String>,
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
                .border_color(rgb(edge))
                .bg(rgb(fill))
                .cursor_pointer()
                .hover(|el| el.border_color(rgb(MUTED)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    pick(this, i, value.clone(), window, cx);
                }))
                .child(label(choice.label, text)),
        );
    }
    chips
}

/// A row that opens something: what it is, what it is now, and an arrow.
fn opens(id: &'static str, name: &'static str, now: String) -> Stateful<Div> {
    row()
        .id(id)
        .h(px(30.))
        .px_2()
        .gap_2()
        .rounded_md()
        .cursor_pointer()
        .hover(|el| el.bg(rgb(HOVER)))
        .child(label(name, MUTED).w(px(52.)).flex_none())
        .child(label(now, TEXT).flex_1().min_w_0().truncate())
        .child(icon(IconName::ChevronRight, 13.).text_color(rgb(MUTED)))
}

impl Desktop {
    pub(super) fn toggle_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel.take().is_none() {
            let agents = Agents::load(&self.home.catalog);
            self.panel = Some(Panel {
                anchor: window.mouse_position(),
                page: Page::Settings,
                more: false,
                agents: agents
                    .map(Option::unwrap_or_default)
                    .map_err(|error| error.to_string()),
            });
            self.list_models(window, cx);
        }
        cx.notify();
    }

    pub(super) fn close_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.panel = None;
        self.focus_input(window, cx);
        cx.notify();
    }

    /// Read each provider's models in the background, keeping the last lists
    /// on screen meanwhile.
    pub(super) fn list_models(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for provider in providers::names() {
            let known = self.lists.get(&provider);
            if matches!(known, Some(Listing::Loading)) {
                continue;
            }
            if !matches!(known, Some(Listing::Ready(_))) {
                self.lists.insert(provider, Listing::Loading);
            }
            let (accounts, asked) = (self.home.accounts.clone(), provider);
            let task = cx
                .background_executor()
                .spawn(async move { providers::models(asked, &accounts) });
            cx.spawn_in(window, async move |this, cx| {
                let listed = match task.await {
                    Ok(models) => Listing::Ready(models),
                    Err(error) => Listing::Failed(error.to_string()),
                };
                let _ = this.update(cx, |this, cx| {
                    this.lists.insert(provider, listed);
                    let home = this.home.clone();
                    this.chats[this.active].prepare(&home);
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// Change the open chat's settings. A saved chat asks first when its next
    /// message would cost its context again.
    pub(super) fn edit(&mut self, edits: Vec<Edit>, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.active;
        let chat = &mut self.chats[index];
        if chat.busy || chat.configuring || (chat.options.is_none() && !chat.can_configure) {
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
        let saved = plan
            .save(&self.store, &chat.id)
            .and_then(|()| chat.refresh(&self.store))
            .and_then(|()| chat.load(&self.store));
        if let Err(error) = saved {
            chat.error = Some(error.to_string());
        }
    }

    /// The panel over the window. A click anywhere else closes it.
    pub(super) fn panel_layer(
        &self,
        panel: &Panel,
        viewport: Size<Pixels>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let body = match panel.page {
            Page::Settings => self.settings_page(panel, cx),
            Page::Agents => self.agents_page(panel, cx),
            Page::Models => {
                stack()
                    .gap_2()
                    .child(self.page_title("Model", cx))
                    .child(self.model_list(cx, |this, provider, model, window, cx| {
                        this.show_page(Page::Settings, cx);
                        let edit = Edit::Model {
                            provider: Some(provider),
                            model: Some(model),
                        };
                        this.edit(vec![edit], window, cx);
                    }))
            }
        };
        div()
            .id("panel-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.close_panel(window, cx)),
            )
            .child(
                div()
                    .id("panel")
                    .absolute()
                    .right(
                        (viewport.width - panel.anchor.x - px(120.))
                            .clamp(px(10.), (viewport.width - px(350.)).max(px(10.))),
                    )
                    .bottom(
                        (viewport.height - panel.anchor.y + px(16.))
                            .min((viewport.height - px(340.)).max(px(10.))),
                    )
                    .w(px(340.))
                    .max_h((panel.anchor.y - px(64.)).clamp(px(280.), px(560.)))
                    .overflow_y_scroll()
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .p_2()
                    .bg(rgb(PANEL))
                    .border_1()
                    .border_color(rgb(LINE))
                    .rounded_lg()
                    .shadow_lg()
                    .font_family(".SystemUIFont")
                    .child(body),
            )
    }

    fn show_page(&mut self, page: Page, cx: &mut Context<Self>) {
        if let Some(panel) = &mut self.panel {
            panel.page = page;
        }
        cx.notify();
    }

    fn page_title(&self, name: &'static str, cx: &mut Context<Self>) -> Div {
        row()
            .gap_1()
            .child(
                Button::new("panel-back")
                    .xsmall()
                    .ghost()
                    .icon(IconName::ArrowLeft)
                    .tooltip("Back")
                    .on_click(cx.listener(|this, _, _, cx| this.show_page(Page::Settings, cx))),
            )
            .child(label(name, TEXT).text_size(px(13.)))
    }

    /// A dot and a way back for settings the chat changed.
    fn changed(
        &self,
        id: &'static str,
        chat: &Chat,
        fields: &'static [Field],
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let views = chat.config.as_ref()?.inspect();
        let explicit = |view: &ParameterView| view.explicit && fields.contains(&view.field);
        views.iter().any(explicit).then(|| {
            row()
                .gap_1()
                .child(div().size(px(6.)).rounded_full().bg(rgb(0x887bff)))
                .child(
                    Button::new(id)
                        .xsmall()
                        .ghost()
                        .icon(IconName::Undo2)
                        .tooltip("Return to the agent's setting")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let resets = fields.iter().map(|field| Edit::Reset(*field));
                            this.edit(resets.collect(), window, cx);
                        })),
                )
        })
    }

    fn settings_page(&self, panel: &Panel, cx: &mut Context<Self>) -> Div {
        let chat = &self.chats[self.active];
        let config = chat.shown();
        let served = chat.served.as_ref();
        let Ok(values) = config.values() else {
            return stack().child(label("These settings can't be read.", MUTED));
        };
        let section = |name, reset: Option<Div>, body: AnyElement| {
            let head = row().h(px(20.)).justify_between();
            stack()
                .px_2()
                .gap_1()
                .child(head.child(label(name, MUTED)).children(reset))
                .child(body)
        };
        let provider = chat.provider();
        let provider = providers::label(&provider);
        let model = served.map_or(config.model().as_str(), |served| &served.name);
        let agent = opens("panel-agent", "Agent", crate::label(&config));
        let agent = agent.on_click(cx.listener(|this, _, _, cx| this.show_page(Page::Agents, cx)));
        let model = opens("panel-model", "Model", format!("{model} · {provider}")).on_click(
            cx.listener(|this, _, window, cx| {
                this.filter
                    .update(cx, |state, cx| state.set_value("", window, cx));
                this.filter.update(cx, |state, cx| state.focus(window, cx));
                this.show_page(Page::Models, cx);
            }),
        );
        let reset = self.changed("reset-model", chat, &[Field::Model, Field::Provider], cx);
        let mut page = stack().gap_2().child(
            stack()
                .child(agent)
                .child(row().child(model.flex_1().min_w_0()).children(reset)),
        );
        let efforts = options::efforts(served, &values.reasoning);
        if !efforts.is_empty() {
            let reset = self.changed("reset-reasoning", chat, &[Field::Reasoning], cx);
            let chips = chips("reasoning", efforts, cx, |this, _, effort, window, cx| {
                this.edit(vec![Edit::Reasoning(effort)], window, cx);
            });
            page = page.child(section("Reasoning", reset, chips.into_any_element()));
        }
        if let Some(fast) = options::fast(served, values.speed) {
            let reset = self.changed("reset-fast", chat, &[Field::Speed], cx);
            let switch = Switch::new("fast")
                .small()
                .checked(fast)
                .on_click(cx.listener(|this, on: &bool, window, cx| {
                    let speed = if *on { Speed::Fast } else { Speed::Standard };
                    this.edit(vec![Edit::Speed(speed)], window, cx);
                }));
            page = page.child(
                row()
                    .px_2()
                    .h(px(24.))
                    .gap_2()
                    .child(label("Fast mode", MUTED).flex_1())
                    .children(reset)
                    .child(switch),
            );
        }
        let reset = self.changed("reset-permissions", chat, &[Field::Permissions], cx);
        let modes = options::permissions(values.permissions);
        let modes = chips("permissions", modes, cx, |this, _, mode, window, cx| {
            this.edit(vec![Edit::Permissions(mode)], window, cx);
        });
        page = page.child(section("Permissions", reset, modes.into_any_element()));
        if panel.more {
            let windows = options::windows(served, values.context);
            if !windows.is_empty() {
                let reset = self.changed("reset-window", chat, &[Field::Context], cx);
                let chips = chips("window", windows, cx, |this, _, size, window, cx| {
                    this.edit(vec![Edit::Context(size)], window, cx);
                });
                page = page.child(section("Context window", reset, chips.into_any_element()));
            }
            let reset = self.changed("reset-harness", chat, &[Field::Harness], cx);
            let harnesses = options::harnesses(served, &values.harness);
            let chips_ = chips("harness", harnesses, cx, |this, _, harness, window, cx| {
                this.edit(vec![Edit::Harness(harness)], window, cx);
            });
            page = page.child(section("Harness", reset, chips_.into_any_element()));
            let reset = self.changed("reset-summaries", chat, &[Field::Compaction], cx);
            let summaries = options::summaries(values.compaction);
            let chips_ = chips("summaries", summaries, cx, |this, _, when, window, cx| {
                if let Ok(mode) = agents::summaries(&when) {
                    this.edit(vec![Edit::Compaction(mode)], window, cx);
                }
            });
            page = page.child(section(
                "Summarize the chat",
                reset,
                chips_.into_any_element(),
            ));
            let reset = self.changed(
                "reset-tools",
                chat,
                &[Field::Capabilities, Field::ProviderTools, Field::Tools],
                cx,
            );
            let apps = config.application_tools().to_vec();
            let grants = options::grants(served, &values, &apps);
            let chips_ = chips("tools", grants, cx, move |this, _, grant, window, cx| {
                let chosen = options::regranted(&values, &apps, grant);
                let edit = if matches!(grant, agents::Grant::Application(_)) {
                    Edit::Application(agents::application_tools(&chosen))
                } else {
                    let (local, hosted) = agents::split(&chosen);
                    Edit::Tools(local, hosted)
                };
                this.edit(vec![edit], window, cx);
            });
            page = page.child(section("Tools", reset, chips_.into_any_element()));
        }
        let more = Button::new("panel-more")
            .xsmall()
            .ghost()
            .label(if panel.more { "Less" } else { "More" })
            .icon(if panel.more {
                IconName::ChevronUp
            } else {
                IconName::ChevronDown
            })
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(panel) = &mut this.panel {
                    panel.more = !panel.more;
                }
                cx.notify();
            }));
        let edit = Button::new("panel-edit")
            .xsmall()
            .ghost()
            .label("Edit agent")
            .on_click(cx.listener(|this, _, window, cx| {
                let config = this.chats[this.active].shown();
                let name = config.spec().metadata["label"].as_str().map(str::to_owned);
                this.open_editor(name, window, cx);
            }));
        page.child(row().justify_between().child(more).child(edit))
    }

    fn agents_page(&self, panel: &Panel, cx: &mut Context<Self>) -> Div {
        let page = stack().gap_1().child(self.page_title("Agent", cx));
        let saved = match &panel.agents {
            Ok(saved) => saved,
            Err(error) => return page.child(label(error.clone(), 0xf0aaa2).px_2()),
        };
        let config = self.chats[self.active].shown();
        let now = config.spec().metadata["label"].as_str();
        let mut list = stack();
        for (i, (name, agent)) in saved.agents.iter().enumerate() {
            let (chosen, edited) = (name.clone(), name.clone());
            let agent = agent.clone();
            let detail = format!("{} · {}", agent.model, providers::label(&agent.provider));
            let entry = row()
                .id(("agent-choice", i))
                .flex_1()
                .min_w_0()
                .px_2()
                .py_1()
                .gap_2()
                .rounded_md()
                .cursor_pointer()
                .hover(|el| el.bg(rgb(HOVER)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.show_page(Page::Settings, cx);
                    this.use_agent(&chosen, &agent, window, cx);
                }))
                .child(
                    stack()
                        .flex_1()
                        .min_w_0()
                        .child(label(name.clone(), TEXT).text_size(px(13.)).truncate())
                        .child(label(detail, MUTED).truncate()),
                )
                .when(now == Some(name), |el| el.child(icon(IconName::Check, 14.)));
            list = list.child(
                row().gap_1().child(entry).child(
                    Button::new(("agent-edit", i))
                        .xsmall()
                        .ghost()
                        .icon(IconName::Settings2)
                        .tooltip("Edit")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_editor(Some(edited.clone()), window, cx);
                        })),
                ),
            );
        }
        if saved.agents.is_empty() {
            list = list.child(label("No saved agents yet.", MUTED).px_2().py_1());
        }
        page.child(list).child(
            row().child(
                Button::new("agent-new")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Plus)
                    .label("New agent")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_editor(None, window, cx);
                    })),
            ),
        )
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

    /// Every connected provider's models, narrowed by the filter.
    pub(super) fn model_list(
        &self,
        cx: &mut Context<Self>,
        pick: impl Fn(&mut Self, String, String, &mut Window, &mut Context<Self>) + Clone + 'static,
    ) -> Div {
        let wanted = self.filter.read(cx).value().trim().to_ascii_lowercase();
        let mut list = stack()
            .id("model-list")
            .max_h(px(380.))
            .overflow_y_scroll()
            .gap_2();
        let mut n = 0usize;
        for (provider, listing) in &self.lists {
            let mut group = stack().child(label(providers::label(provider), MUTED).px_2());
            match listing {
                Listing::Loading => group = group.child(label("Loading…", MUTED).px_2()),
                Listing::Failed(error) => {
                    group = group.child(label(error.clone(), 0x8a8a8a).px_2());
                }
                Listing::Ready(models) => {
                    let matches = |served: &&ServedModel| {
                        served.id.to_ascii_lowercase().contains(&wanted)
                            || served.name.to_ascii_lowercase().contains(&wanted)
                    };
                    let mut found = models.iter().filter(matches);
                    for served in found.by_ref().take(SHOWN) {
                        n += 1;
                        let (provider, model) = ((*provider).to_owned(), served.id.clone());
                        let pick = pick.clone();
                        let window = options::window(Some(served), ContextSize::ModelDefault);
                        group = group.child(
                            row()
                                .id(("model", n))
                                .h(px(26.))
                                .flex_none()
                                .px_2()
                                .gap_2()
                                .rounded_md()
                                .cursor_pointer()
                                .hover(|el| el.bg(rgb(HOVER)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    pick(this, provider.clone(), model.clone(), window, cx);
                                }))
                                .child(label(served.name.clone(), TEXT).flex_1().truncate())
                                .children(window.map(|n| label(options::size(n), MUTED))),
                        );
                    }
                    let rest = found.count();
                    if rest > 0 {
                        let more = format!("{rest} more. Type to find one.");
                        group = group.child(label(more, MUTED).px_2());
                    }
                }
            }
            list = list.child(group);
        }
        stack()
            .gap_2()
            .child(Input::new(&self.filter).small())
            .child(list)
    }
}
