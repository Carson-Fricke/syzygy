//! Editing saved agents. What is edited here changes the agent for new chats;
//! an open chat gets it only when the operator says so.

use super::motion::Button;
use super::{
    Desktop,
    options::{self, Choice},
    panel::{chips, field},
    view::{LINE, MUTED, TEXT, icon, label, row, stack},
};
use crate::{Result, catalog::Agents, providers};
use gpui::{prelude::*, *};
use gpui_component::{
    Disableable, IconName, Selectable, Sizable,
    button::ButtonVariants,
    input::{Input, InputState},
    tab::{Tab, TabBar},
};
use runtime::engine::configuration::*;
use syzygy_app_definitions::{
    agents::{self, Agent, PERMISSIONS},
    tools::GRANTS,
};

pub(super) struct Editor {
    /// The agents as they were read.
    saved: Agents,
    /// The name it is saved under, or `None` for a new agent.
    from: Option<String>,
    agent: Agent,
    tab: usize,
    /// The model list is open in place of the model's name.
    picking: bool,
    skills: Vec<String>,
    name: Entity<InputState>,
    instructions: Entity<InputState>,
    budget: Entity<InputState>,
    pub(super) notice: Option<(String, u32)>,
}

impl Editor {
    /// The agent as it stands, with what was typed.
    fn agent(&self, cx: &App) -> Result<Agent> {
        let budget = self.budget.read(cx).value();
        let budget = match budget.trim() {
            "" => None,
            text => Some(text.parse().map_err(|_| "the budget is a whole number")?),
        };
        Ok(Agent {
            instructions: self.instructions.read(cx).value().trim().to_owned(),
            delegation_budget: budget,
            ..self.agent.clone()
        })
    }

    fn name(&self, cx: &App) -> String {
        self.name.read(cx).value().trim().to_owned()
    }

    pub(super) fn dirty(&self, cx: &App) -> bool {
        let Some(from) = &self.from else {
            return true;
        };
        let agent = self.agent(cx).ok();
        self.name(cx) != *from || agent.as_ref() != self.saved.agents.get(from)
    }
}

/// `name` and a number when it is taken.
fn unused(agents: &Agents, name: &str) -> String {
    let numbered = (2..).map(|n| format!("{name} {n}"));
    let mut names = std::iter::once(name.to_owned()).chain(numbered);
    names
        .find(|name| !agents.agents.contains_key(name))
        .expect("numbers don't run out")
}

fn on_off(chosen: Option<bool>, default: bool) -> Vec<Choice<Option<bool>>> {
    let own = if default { "on" } else { "off" };
    [
        (format!("Model default ({own})"), None),
        ("On".into(), Some(true)),
        ("Off".into(), Some(false)),
    ]
    .map(|(label, value)| Choice {
        label,
        value,
        selected: value == chosen,
    })
    .into()
}

/// Names that can each be on or off.
fn names<'a>(all: impl Iterator<Item = &'a String>, chosen: &[String]) -> Vec<Choice<String>> {
    let missing = chosen.iter();
    let mut all: Vec<_> = all.collect();
    all.extend(
        missing
            .filter(|name| !all.contains(name))
            .collect::<Vec<_>>(),
    );
    let offered = all.into_iter().map(|name| Choice {
        label: name.clone(),
        value: name.clone(),
        selected: chosen.contains(name),
    });
    offered.collect()
}

impl Desktop {
    /// Edit a saved agent, or a new one like the open chat's model. An edit
    /// that isn't saved yet stays open instead.
    pub(super) fn open_editor(
        &mut self,
        name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.panel = None;
        self.editing = true;
        cx.notify();
        if self.editor.as_ref().is_some_and(|editor| editor.dirty(cx)) {
            return;
        }
        let read = Agents::load(&self.home.catalog).map(Option::unwrap_or_default);
        let skills = self.home.skills().unwrap_or_default().into_keys().collect();
        let (saved, notice) = match read {
            Ok(saved) => (saved, None),
            Err(error) => (Agents::default(), Some((error.to_string(), 0xf0aaa2))),
        };
        let text = |lines: Option<(usize, usize)>, hint: &'static str| {
            move |window: &mut Window, cx: &mut Context<InputState>| {
                let state = InputState::new(window, cx).placeholder(hint);
                match lines {
                    Some((least, most)) => state.auto_grow(least, most),
                    None => state,
                }
            }
        };
        let (name_, instructions, budget) = (
            text(None, "Name"),
            text(Some((10, 22)), "What this agent should do"),
            text(None, "16"),
        );
        self.editor = Some(Editor {
            saved,
            from: None,
            agent: Agent::default(),
            tab: 0,
            picking: false,
            skills,
            name: cx.new(|cx| name_(window, cx)),
            instructions: cx.new(|cx| instructions(window, cx)),
            budget: cx.new(|cx| budget(window, cx)),
            notice,
        });
        self.edit_agent(name, window, cx);
    }

    /// Show the agent saved as `name`, or a new one.
    fn edit_agent(&mut self, name: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let like = self.plain_agent();
        let Some(editor) = &mut self.editor else {
            return;
        };
        let found = name.and_then(|name| Some((editor.saved.agents.get(&name)?.clone(), name)));
        let (agent, from) = match found {
            Some((agent, name)) => (agent, Some(name)),
            None => (like, None),
        };
        let shown = match &from {
            Some(name) => name.clone(),
            None if editor.saved.agents.is_empty() => agents::DEFAULT_AGENT.into(),
            None => unused(&editor.saved, "New agent"),
        };
        editor.from = from;
        self.show_agent(shown, agent, window, cx);
    }

    fn show_agent(
        &mut self,
        name: String,
        agent: Agent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        let budget = agent.delegation_budget.map(|budget| budget.to_string());
        for (input, text) in [
            (&editor.name, name),
            (&editor.instructions, agent.instructions.clone()),
            (&editor.budget, budget.unwrap_or_default()),
        ] {
            input.update(cx, |state, cx| state.set_value(text, window, cx));
        }
        editor.agent = agent;
        editor.picking = false;
        cx.notify();
    }

    /// An agent that only names the open chat's model.
    fn plain_agent(&self) -> Agent {
        let chat = &self.chats[self.active];
        Agent::plain(&chat.provider(), chat.shown().model())
    }

    fn change_agent(&mut self, change: impl FnOnce(&mut Agent), cx: &mut Context<Self>) {
        if let Some(editor) = &mut self.editor {
            change(&mut editor.agent);
            editor.notice = None;
        }
        cx.notify();
    }

    /// Save the agent, and give it to the open chat when `apply`.
    fn save_agent(&mut self, apply: bool, window: &mut Window, cx: &mut Context<Self>) {
        let primary = self.plain_agent();
        let path = self.home.catalog.clone();
        let Some(editor) = &mut self.editor else {
            return;
        };
        let name = editor.name(cx);
        let saved = editor.agent(cx).and_then(|agent| {
            // Someone may have edited the file since it was read.
            let mut agents = Agents::load(&path)?.unwrap_or_default();
            if let Some(from) = editor.from.as_ref()
                && agents.agents.get(from) != editor.saved.agents.get(from)
            {
                return Err("This agent changed on disk. Reopen it before saving.".into());
            }
            agents.put(editor.from.as_deref(), &name, agent.clone(), &primary)?;
            agents.save(&path)?;
            Ok((agents, agent))
        });
        match saved {
            Ok((agents, agent)) => {
                editor.saved = agents;
                editor.from = Some(name.clone());
                editor.agent = agent.clone();
                editor.notice = Some(("Saved. New chats use it.".into(), 0x80c3b2));
                if self.settings_page.open {
                    self.editing = false;
                    self.settings_page.finish_agent(window);
                    self.reload_settings(Some(name.clone()), cx);
                }
                if apply {
                    self.editing = false;
                    self.use_agent(&name, &agent, window, cx);
                }
            }
            Err(error) => editor.notice = Some((error.to_string(), 0xf0aaa2)),
        }
        cx.notify();
    }

    pub(super) fn editor_pane(
        &self,
        editor: &Editor,
        column: Pixels,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let dirty = editor.dirty(cx);
        let head = row()
            .gap_2()
            .child(
                Button::new("editor-back")
                    .small()
                    .ghost()
                    .icon(IconName::ArrowLeft)
                    .tooltip("Back")
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.settings_page.open {
                            this.settings_back(window, cx);
                            return;
                        }
                        this.editing = false;
                        cx.notify();
                    })),
            )
            .child(label("Agents", TEXT).text_size(px(18.)).flex_1())
            .child(
                Button::new("editor-duplicate")
                    .small()
                    .ghost()
                    .icon(IconName::Copy)
                    .label("Duplicate")
                    .disabled(editor.from.is_none())
                    .on_click(cx.listener(|this, _, window, cx| {
                        let Some(editor) = &mut this.editor else {
                            return;
                        };
                        let Ok(agent) = editor.agent(cx) else {
                            return;
                        };
                        let name = unused(&editor.saved, &format!("{} copy", editor.name(cx)));
                        (editor.from, editor.notice) = (None, None);
                        this.show_agent(name, agent, window, cx);
                    })),
            );
        let mut tabs = row().flex_wrap().gap_1();
        for (i, name) in editor.saved.agents.keys().enumerate() {
            let opened = name.clone();
            tabs = tabs.child(
                Button::new(("editor-agent", i))
                    .small()
                    .ghost()
                    .label(name.clone())
                    .selected(editor.from.as_ref() == Some(name))
                    .disabled(dirty && editor.from.as_ref() != Some(name))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(editor) = &mut this.editor {
                            editor.notice = None;
                        }
                        this.edit_agent(Some(opened.clone()), window, cx);
                    })),
            );
        }
        tabs = tabs.child(
            Button::new("editor-new")
                .small()
                .ghost()
                .icon(IconName::Plus)
                .label("New")
                .disabled(dirty)
                .on_click(cx.listener(|this, _, window, cx| this.edit_agent(None, window, cx))),
        );
        let page = match editor.tab {
            0 => self.general_tab(editor, cx),
            1 => self.instructions_tab(editor, cx),
            _ => self.access_tab(editor, cx),
        };
        let foot = row()
            .gap_2()
            .child(match &editor.notice {
                Some((text, color)) => label(text.clone(), *color).flex_1().min_w_0(),
                None => div().flex_1(),
            })
            .when(dirty, |el| {
                el.child(
                    Button::new("editor-discard")
                        .small()
                        .ghost()
                        .label("Discard changes")
                        .on_click(cx.listener(|this, _, window, cx| {
                            let Some(editor) = &mut this.editor else {
                                return;
                            };
                            editor.notice = None;
                            let first = editor.saved.agents.keys().next().cloned();
                            let from = editor.from.clone().or(first);
                            // With nothing saved there is no agent to return to.
                            if from.is_none() {
                                (this.editor, this.editing) = (None, false);
                                cx.notify();
                            }
                            this.edit_agent(from, window, cx);
                        })),
                )
            })
            .when(!self.settings_page.open, |el| {
                el.child(
                    Button::new("editor-use")
                        .small()
                        .label(if dirty {
                            "Save and use in this chat"
                        } else {
                            "Use in this chat"
                        })
                        .disabled(!self.chats[self.active].can_edit_settings())
                        .on_click(
                            cx.listener(|this, _, window, cx| this.save_agent(true, window, cx)),
                        ),
                )
            })
            .child(
                Button::new("editor-save")
                    .small()
                    .primary()
                    .label("Save")
                    .disabled(!dirty)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.save_agent(false, window, cx);
                    })),
            );
        let body = stack()
            .w(column)
            .flex_1()
            .min_h_0()
            .gap_4()
            .py_4()
            .child(head)
            .child(tabs)
            .child(
                TabBar::new("editor-tabs")
                    .underline()
                    .selected_index(editor.tab)
                    .children(["General", "Instructions", "Access"].map(|t| Tab::new().label(t)))
                    .on_click(cx.listener(|this, tab: &usize, _, cx| {
                        if let Some(editor) = &mut this.editor {
                            editor.tab = *tab;
                        }
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("editor-page")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(page),
            )
            .child(foot.pt_3().border_t_1().border_color(rgb(LINE)));
        stack()
            .flex_1()
            .min_h_0()
            .items_center()
            .font_family(".SystemUIFont")
            .child(body)
    }

    fn general_tab(&self, editor: &Editor, cx: &mut Context<Self>) -> Div {
        let agent = &editor.agent;
        let served = providers::known(&agent.provider, &agent.model, &self.home.accounts);
        let served = served.as_ref();
        let provider = providers::label(&agent.provider);
        let model = served.map_or(&agent.model, |served| &served.name);
        let current = Button::new("editor-model")
            .small()
            .child(label(format!("{model} · {provider}"), TEXT))
            .child(icon(IconName::ChevronDown, 14.))
            .on_click(cx.listener(|this, _, window, cx| {
                this.filter.update(cx, |state, cx| {
                    state.set_placeholder("Find a model", window, cx);
                    state.set_value("", window, cx);
                });
                if let Some(editor) = &mut this.editor {
                    editor.picking = !editor.picking;
                }
                this.list_models(window, cx);
                cx.notify();
            }));
        let mut choose = stack().gap_2().child(row().child(current));
        if editor.picking {
            let list = self.model_list(cx, |this, provider, model, _, cx| {
                if let Some(editor) = &mut this.editor {
                    editor.picking = false;
                }
                this.change_agent(
                    |agent| {
                        if (&agent.provider, &agent.model) != (&provider, &model) {
                            // These belong to the model it had.
                            agent.reasoning_effort = None;
                            agent.fast = None;
                            agent.context_window = None;
                        }
                        if agent.provider != provider {
                            agent.wire_contract = None;
                        }
                        (agent.provider, agent.model) = (provider, model);
                    },
                    cx,
                );
            });
            choose = choose.child(list.p_2().border_1().border_color(rgb(LINE)).rounded_md());
        }
        let mut page = stack()
            .gap_4()
            .child(field("Name", Input::new(&editor.name).small()))
            .child(field("Model", choose));
        let chosen = agent.reasoning_effort.as_deref().unwrap_or_default();
        let mut efforts = options::efforts(served, chosen);
        if !efforts.is_empty() {
            for effort in &mut efforts {
                effort.selected = effort.value == chosen;
            }
            let own = options::effort(served, "");
            if own.is_empty() {
                efforts.retain(|effort| !effort.value.is_empty());
            }
            let own = match own {
                "" => "Model default".into(),
                own => format!("Model default ({})", options::effort_name(own)),
            };
            efforts.insert(
                0,
                Choice {
                    label: own,
                    value: String::new(),
                    selected: chosen.is_empty(),
                },
            );
            let chips = chips("agent-reasoning", efforts, cx, |this, _, effort, _, cx| {
                let effort = (!effort.is_empty()).then_some(effort);
                this.change_agent(|agent| agent.reasoning_effort = effort, cx);
            });
            page = page.child(field("Reasoning", chips));
        }
        if let Some(own) = options::fast(served, Speed::ModelDefault) {
            let choices = on_off(agent.fast, own);
            let chips = chips("agent-fast", choices, cx, |this, _, fast, _, cx| {
                this.change_agent(|agent| agent.fast = fast, cx);
            });
            page = page.child(field("Fast mode", chips));
        }
        let size = agent
            .context_window
            .map_or(ContextSize::ModelDefault, ContextSize::Tokens);
        let windows = options::windows(served, size);
        if !windows.is_empty() {
            let chips = chips("agent-window", windows, cx, |this, _, size, _, cx| {
                let size = match size {
                    ContextSize::ModelDefault => None,
                    ContextSize::Tokens(tokens) => Some(tokens),
                };
                this.change_agent(|agent| agent.context_window = size, cx);
            });
            page = page.child(field("Context window", chips));
        }
        let harness = agents::harness(agent.harness.as_deref().unwrap_or("default"));
        let harnesses = options::harnesses(served, &harness);
        let harnesses = chips("agent-harness", harnesses, cx, |this, _, pick, _, cx| {
            let id = match pick {
                HarnessPick::Named(id) => Some(id),
                _ => None,
            };
            this.change_agent(|agent| agent.harness = id, cx);
        });
        if let Ok(contract) = providers::wire_contract(&agent.provider) {
            let choices = vec![
                options::Choice {
                    label: "Automatic".into(),
                    value: None,
                    selected: agent.wire_contract.is_none(),
                },
                options::Choice {
                    label: contract.to_string(),
                    value: Some(contract.clone()),
                    selected: agent.wire_contract.as_ref() == Some(&contract),
                },
            ];
            let control = chips("agent-wire", choices, cx, |this, _, pick, _, cx| {
                this.change_agent(|agent| agent.wire_contract = pick, cx);
            });
            page = page.child(field("Wire contract", control));
        }
        let when = agent.compaction.as_deref().unwrap_or("on");
        let when = match agents::summaries(when) {
            Ok(Compaction::Summary { threshold }) => Some(*threshold.initial()),
            _ => None,
        };
        let summaries = options::summaries(when);
        let summaries = chips("agent-summaries", summaries, cx, |this, _, when, _, cx| {
            let when = (when != "on").then_some(when);
            this.change_agent(|agent| agent.compaction = when, cx);
        });
        page.child(field("Harness", harnesses))
            .child(field("Compaction setting", summaries))
    }

    fn instructions_tab(&self, editor: &Editor, cx: &mut Context<Self>) -> Div {
        let alone = editor.agent.replace_prompt;
        let choices = [
            ("Add to the harness's prompt", false),
            ("Use only this", true),
        ];
        let choices = choices.map(|(label, value)| Choice {
            label: label.into(),
            value,
            selected: value == alone,
        });
        let chips = chips(
            "agent-prompt",
            choices.into(),
            cx,
            |this, _, alone, _, cx| {
                this.change_agent(|agent| agent.replace_prompt = alone, cx);
            },
        );
        stack()
            .gap_3()
            .child(chips)
            .child(Input::new(&editor.instructions))
    }

    fn access_tab(&self, editor: &Editor, cx: &mut Context<Self>) -> Div {
        let agent = &editor.agent;
        let served = providers::known(&agent.provider, &agent.model, &self.home.accounts);
        let mode = agent.permissions.as_deref();
        let mode = mode.and_then(|id| agents::permission_mode(id).ok());
        let modes = options::permissions(mode.unwrap_or(agents::DEFAULT_PERMISSIONS));
        let modes = chips("agent-permissions", modes, cx, |this, _, mode, _, cx| {
            let known = PERMISSIONS.iter().find(|(known, ..)| *known == mode);
            let id = known.map(|(_, id, _)| (*id).to_owned());
            this.change_agent(|agent| agent.permissions = id, cx);
        });
        let mut page = stack().gap_4().child(field("Permissions", modes));
        if let Ok(config) = agent.definition(Some(&editor.name(cx)))
            && let Ok(values) = config.values()
        {
            let apps = config.application_tools().to_vec();
            let grants = options::grants(served.as_ref(), &values, &apps);
            let chips = chips("agent-tools", grants, cx, move |this, _, grant, _, cx| {
                let chosen = options::regranted(&values, &apps, grant);
                let chosen = GRANTS.iter().filter(|(grant, ..)| chosen.contains(grant));
                let chosen = chosen.map(|(_, id, _)| (*id).to_owned()).collect();
                this.change_agent(|agent| agent.tools = Some(chosen), cx);
            });
            page = page.child(field("Tools", chips));
        }
        let skills = names(editor.skills.iter(), &agent.skills);
        page = page.child(field(
            "Skills",
            if skills.is_empty() {
                let folder = self.home.directory.join("skills");
                label(format!("Put Markdown files in {}.", folder.display()), TEXT)
            } else {
                let offered = skills.clone();
                chips("agent-skills", skills, cx, move |this, i, _, _, cx| {
                    let chosen = options::toggled(&offered, i);
                    this.change_agent(|agent| agent.skills = chosen, cx);
                })
            },
        ));
        let others = editor.saved.agents.keys();
        let others = others.filter(|name| Some(*name) != editor.from.as_ref());
        let delegates = names(others, &agent.delegates);
        let any = !agent.delegates.is_empty();
        page = page.child(field(
            "Can hand tasks to",
            if delegates.is_empty() {
                label(
                    "Save an agent with the provider and model you want, then select it here.",
                    TEXT,
                )
            } else {
                let offered = delegates.clone();
                chips(
                    "agent-delegates",
                    delegates,
                    cx,
                    move |this, i, _, _, cx| {
                        let chosen = options::toggled(&offered, i);
                        this.change_agent(|agent| agent.delegates = chosen, cx);
                    },
                )
            },
        ));
        page.when(any, |el| {
            let input = Input::new(&editor.budget).small().w(px(90.));
            el.child(label("Each agent uses its own provider and model. Cross-provider tasks start with fresh context.", MUTED))
                .child(field("Tasks it can hand out in one chat", input))
                .child(label("A task that can delegate further uses more.", MUTED))
        })
    }
}
