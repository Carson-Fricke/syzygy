use super::super::view::STAR;
use super::*;
use syzygy_app_definitions::tools::{self, Grant};

fn item(
    id: &'static str,
    i: usize,
    name: String,
    detail: Option<String>,
    selected: bool,
) -> Stateful<Div> {
    let text = stack()
        .flex_1()
        .min_w_0()
        .child(
            label(name, if selected { 0xe2dbff } else { TEXT })
                .text_size(px(14.))
                .truncate(),
        )
        .when_some(detail, |el, text| {
            el.child(
                div()
                    .text_size(px(12.))
                    .line_height(px(17.))
                    .text_color(rgb(MUTED))
                    .child(text),
            )
        });
    row()
        .id((id, i))
        .debug_selector(|| format!("{id}-{i}"))
        .px(px(11.))
        .py(px(10.))
        .flex_none()
        .gap_2()
        .rounded(px(8.))
        .cursor_pointer()
        .when(selected, |el| el.bg(rgb(0x373242)))
        .hover(|el| el.bg(rgb(0x39393c)))
        .child(text)
        .when(selected, |el| {
            el.child(icon(IconName::Check, 17.).text_color(rgb(0xc3b6ff)))
        })
}

fn choices<T: 'static>(
    list: Vec<Choice<T>>,
    cx: &mut Context<Desktop>,
    describe: impl Fn(&T) -> Option<String>,
    edit: impl Fn(T) -> crate::Result<Edit>,
) -> Div {
    let mut body = stack().gap_1().pb_3();
    for (i, choice) in list.into_iter().enumerate() {
        let detail = describe(&choice.value);
        let selected = choice.selected;
        let change = edit(choice.value).map_err(|e| e.to_string());
        body = body.child(
            item("setting-choice", i, choice.label, detail, selected).on_click(cx.listener(
                move |this, _, w, cx| {
                    if selected {
                        this.show_page(Page::Settings, w, cx)
                    } else {
                        this.pick(change.clone(), w, cx)
                    }
                },
            )),
        );
    }
    body
}

fn tool_group(grant: Grant) -> (u8, &'static str) {
    use syzygy_app_definitions::workflows;
    use syzygy_harness::profiles::web;

    match grant {
        Grant::Local(_) => (0, "Workspace"),
        Grant::Application(workflows::LAUNCH) => (1, "Workflows"),
        Grant::Application(web::SEARCH | web::FETCH | web::BROWSER) => (2, "Web"),
        Grant::Application(_) => (3, "Application"),
        Grant::Hosted(_) => (4, "Provider"),
    }
}

impl Panel {
    pub(super) fn grants(&self, desktop: &Desktop) -> Vec<Choice<Grant>> {
        self.draft
            .values()
            .map(|values| {
                options::grants(
                    self.served(desktop),
                    &values,
                    self.draft.application_tools(),
                )
            })
            .unwrap_or_default()
    }
}

impl Desktop {
    pub(super) fn choices_page(&self, panel: &Panel, cx: &mut Context<Self>) -> Div {
        let config = &panel.draft;
        let Ok(values) = config.values() else {
            return stack().child(label("Settings unavailable", MUTED));
        };
        let served = panel.served(self);
        match panel.page {
            Page::Agents => self.agents_page(panel, cx),
            Page::Models => self.model_rows(cx, |this, provider, model, w, cx| {
                this.pick_model(provider, model, w, cx)
            }),
            Page::Harness => choices(
                options::harnesses(served, &values.harness),
                cx,
                |v| (*v == HarnessPick::ModelDefault).then(|| "Follow the selected model.".into()),
                |v| Ok(Edit::Harness(v)),
            ),
            Page::Permissions => choices(
                options::permissions(values.permissions),
                cx,
                |mode| {
                    Some(
                        match mode {
                            PermissionMode::ReadOnly => {
                                "Inspect the workspace without editing files."
                            }
                            PermissionMode::Ask => "Ask before making changes.",
                            PermissionMode::AcceptEdits => {
                                "Allow file edits and ask before running commands."
                            }
                            PermissionMode::Autonomous => "Run enabled tools without asking.",
                        }
                        .into(),
                    )
                },
                |v| Ok(Edit::Permissions(v)),
            ),
            Page::Tools => self.tools_page(panel, cx),
            Page::Context => {
                let windows = options::windows(served, values.context);
                if windows.is_empty() {
                    let name = options::window(served, values.context).map_or_else(
                        || "Model default".into(),
                        |n| format!("{} tokens", settings::number(n as usize)),
                    );
                    return stack().pb_3().child(
                        item(
                            "setting-choice",
                            0,
                            name,
                            Some("This model offers one context window.".into()),
                            true,
                        )
                        .on_click(cx.listener(|this, _, w, cx| this.back_panel(w, cx))),
                    );
                }
                choices(
                    windows,
                    cx,
                    |size| {
                        options::window(served, *size)
                            .map(|n| format!("{} tokens", settings::number(n as usize)))
                    },
                    |v| Ok(Edit::Context(v)),
                )
            }
            Page::Compaction => choices(
                options::summaries(values.compaction),
                cx,
                |mode| {
                    Some(match mode.as_str() {
                        "on" => "Summarize when the conversation fills the context window.".into(),
                        "off" => "Keep the full conversation until the window is full.".into(),
                        share => format!("Summarize when {share} of the context window is in use."),
                    })
                },
                |s| agents::summaries(&s).map(Edit::Compaction),
            ),
            Page::Settings | Page::Usage => unreachable!(),
        }
    }

    fn pick(&mut self, change: Result<Edit, String>, window: &mut Window, cx: &mut Context<Self>) {
        match change {
            Ok(edit) => self.stage(vec![edit], true, window, cx),
            Err(err) => {
                if let Some(panel) = &mut self.panel {
                    panel.error = Some(err);
                    cx.notify();
                }
            }
        }
    }

    fn agents_page(&self, panel: &Panel, cx: &mut Context<Self>) -> Div {
        let saved = match &panel.agents {
            Ok(saved) => saved,
            Err(err) => return stack().child(label(err.clone(), 0xf0aaa2).py_2()),
        };
        let now = panel.draft.spec().metadata["label"].as_str();
        let mut list = stack().gap_1().pb_3();
        for (i, (name, agent, editable)) in saved.entries().enumerate() {
            let (chosen, edited) = (name.clone(), name.clone());
            let agent = agent.clone();
            let mut detail = format!("{} · {}", agent.model, providers::label(&agent.provider));
            if now == Some(name) && editable {
                let saved_roles = if agents::uses_builtins(&panel.draft) {
                    &[][..]
                } else {
                    panel.draft.delegates()
                };
                if saved_roles != agent.delegates {
                    detail.push_str(
                        "\nSaved delegates changed. Select to reload all agent settings.",
                    );
                }
            }
            let entry = item(
                "agent-choice",
                i,
                name.clone(),
                Some(detail),
                now == Some(name),
            )
            .flex_1()
            .min_w_0()
            .on_click(cx.listener(move |this, _, w, cx| {
                let config = agent
                    .definition(Some(&chosen))
                    .map(|c| Edit::Agent(Box::new(c)))
                    .map_err(|e| e.to_string());
                this.pick(config, w, cx)
            }));
            if !editable {
                list = list.child(entry);
                continue;
            }
            list = list.child(
                row().gap_1().child(entry).child(
                    Button::new(("agent-edit", i))
                        .small()
                        .ghost()
                        .icon(IconName::Settings2)
                        .tooltip("Edit agent")
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.open_editor(Some(edited.clone()), w, cx)
                        })),
                ),
            );
        }
        list.child(
            row().child(
                Button::new("agent-new")
                    .small()
                    .ghost()
                    .icon(IconName::Plus)
                    .label("New agent")
                    .on_click(cx.listener(|this, _, w, cx| this.open_editor(None, w, cx))),
            ),
        )
    }

    fn query(&self, cx: &App) -> String {
        self.filter.read(cx).value().trim().to_lowercase()
    }

    fn matching_tools(&self, panel: &Panel, cx: &App) -> Vec<Choice<Grant>> {
        let q = self.query(cx);
        let mut all = panel.grants(self);
        all.retain(|g| g.label.to_lowercase().contains(&q));
        all.sort_by_key(|g| tool_group(g.value));
        all
    }

    fn tools_page(&self, panel: &Panel, cx: &mut Context<Self>) -> Div {
        let tools = self.matching_tools(panel, cx);
        let mut list = stack().pb_3();
        if tools.is_empty() {
            return list.child(label("No matching tools", MUTED).p_2());
        }
        let mut last = "";
        for (i, tool) in tools.into_iter().enumerate() {
            let (_, group) = tool_group(tool.value);
            if group != last {
                list = list.child(label(group, MUTED).px_2().pt_2().pb_1());
                last = group;
            }
            list = list.child(
                row()
                    .id(("tool", i))
                    .debug_selector(|| format!("tool-choice-{i}"))
                    .h(px(40.))
                    .px_2()
                    .gap_2()
                    .rounded(px(8.))
                    .cursor_pointer()
                    .hover(|el| el.bg(rgb(HOVER)))
                    .child(
                        label(tool.label, TEXT)
                            .text_size(px(14.))
                            .flex_1()
                            .min_w_0()
                            .truncate(),
                    )
                    .child(layout::toggle(tool.selected))
                    .on_click(
                        cx.listener(move |this, _, w, cx| this.toggle_tool(tool.value, w, cx)),
                    ),
            );
        }
        list
    }

    fn toggle_tool(&mut self, grant: Grant, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = &self.panel else { return };
        let Ok(values) = panel.draft.values() else {
            return;
        };
        let chosen = options::regranted(&values, panel.draft.application_tools(), grant);
        let edit = if matches!(grant, Grant::Application(_)) {
            Edit::Application(tools::application_tools(&chosen))
        } else {
            let (local, hosted) = tools::split(&chosen);
            Edit::Tools(local, hosted)
        };
        self.stage(vec![edit], false, window, cx);
    }

    fn pick_model(
        &mut self,
        provider: String,
        model: String,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .panel
            .as_ref()
            .is_some_and(|p| p.provider == provider && *p.draft.model() == model)
        {
            self.show_page(Page::Settings, w, cx);
        } else {
            self.stage(
                vec![Edit::Model {
                    provider: Some(provider),
                    model: Some(model),
                }],
                true,
                w,
                cx,
            )
        }
    }

    pub(in crate::desktop) fn choose_filtered(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = &self.panel else { return };
        match panel.page {
            Page::Models => {
                let q = self.query(cx);
                let first = self
                    .models(&q, true)
                    .chain(self.models(&q, false))
                    .next()
                    .map(|(provider, model)| (provider.to_owned(), model.id.clone()));
                if let Some((provider, model)) = first {
                    self.pick_model(provider, model, w, cx)
                }
            }
            Page::Tools => {
                if let Some(tool) = self.matching_tools(panel, cx).first() {
                    self.toggle_tool(tool.value, w, cx);
                }
            }
            _ => {}
        }
    }

    /// The agent editor shares the same model rows and provider discovery.
    pub(in crate::desktop) fn model_list(
        &self,
        cx: &mut Context<Self>,
        pick: impl Fn(&mut Self, String, String, &mut Window, &mut Context<Self>) + Clone + 'static,
    ) -> Div {
        stack()
            .gap_2()
            .child(Input::new(&self.filter).small())
            .child(
                stack()
                    .id("model-list")
                    .max_h(px(380.))
                    .overflow_y_scroll()
                    .child(self.model_rows(cx, pick)),
            )
    }

    /// The matching models that are favorites, or those that aren't.
    fn models<'a>(
        &'a self,
        query: &'a str,
        favorite: bool,
    ) -> impl Iterator<Item = (&'static str, &'a ServedModel)> {
        self.lists.iter().flat_map(move |(&provider, list)| {
            let models = match list {
                Listing::Ready(models) => models.as_slice(),
                _ => &[],
            };
            self.matches(models, provider, query, favorite)
                .map(move |model| (provider, model))
        })
    }

    fn matches<'a>(
        &'a self,
        models: &'a [ServedModel],
        provider: &'a str,
        query: &'a str,
        favorite: bool,
    ) -> impl Iterator<Item = &'a ServedModel> {
        let prefs = &self.settings_page.prefs;
        matches(models, provider, query)
            .filter(move |model| prefs.is_favorite(provider, &model.id) == favorite)
    }

    fn set_favorite(
        &mut self,
        provider: &str,
        model: &str,
        favorite: bool,
        cx: &mut Context<Self>,
    ) {
        let saved = self
            .home
            .change_preferences(|prefs| prefs.set_favorite(provider, model, favorite));
        let error = match saved {
            Ok(prefs) => {
                self.settings_page.prefs = prefs;
                None
            }
            Err(error) => Some(error.to_string()),
        };
        if let Some(panel) = &mut self.panel {
            panel.error = error;
        } else if let Some(editor) = &mut self.editor {
            editor.notice = error.map(|text| (text, 0xf0aaa2));
        }
        cx.notify();
    }

    fn model_row(
        &self,
        n: usize,
        provider: &'static str,
        model: &ServedModel,
        favorite: bool,
        cx: &mut Context<Self>,
        pick: impl Fn(&mut Self, String, String, &mut Window, &mut Context<Self>) + 'static,
    ) -> Stateful<Div> {
        let id = model.id.clone();
        let selected = self
            .panel
            .as_ref()
            .is_some_and(|panel| panel.provider == provider && *panel.draft.model() == id);
        let size = options::window(Some(model), ContextSize::ModelDefault).map(options::size);
        // Favorites sit outside their provider's group.
        let detail = if favorite {
            let provider = providers::label(provider);
            Some(size.map_or_else(|| provider.into(), |size| format!("{provider} · {size}")))
        } else {
            size
        };
        let starred = id.clone();
        let star = Button::new(("favorite", n))
            .debug_selector(|| format!("favorite-{n}"))
            .xsmall()
            .ghost()
            .glyph(move |_| {
                img(STAR[usize::from(favorite)].clone())
                    .size(px(16.))
                    .into_any_element()
            })
            .tooltip(if favorite {
                "Remove from favorites"
            } else {
                "Add to favorites"
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.set_favorite(provider, &starred, !favorite, cx);
            }));
        let hovered = SharedString::from(format!("model-row-{n}"));
        item("model", n, model.name.clone(), detail, selected)
            .group(hovered.clone())
            .on_click(
                cx.listener(move |this, _, w, cx| {
                    pick(this, provider.to_owned(), id.clone(), w, cx)
                }),
            )
            .child(
                div()
                    .flex_none()
                    .invisible()
                    .group_hover(hovered, |el| el.visible())
                    .child(star),
            )
    }

    fn model_rows(
        &self,
        cx: &mut Context<Self>,
        pick: impl Fn(&mut Self, String, String, &mut Window, &mut Context<Self>) + Clone + 'static,
    ) -> Div {
        let query = self.query(cx);
        let mut list = stack().gap_1().pb_3();
        let mut n = 0;
        let mut loading = false;
        let mut favorites = stack()
            .gap_1()
            .child(label("Favorites", MUTED).px_2().pt_2());
        for (provider, model) in self.models(&query, true) {
            favorites = favorites.child(self.model_row(n, provider, model, true, cx, pick.clone()));
            n += 1;
        }
        if n > 0 {
            list = list.child(favorites);
        }
        for (&provider, listing) in &self.lists {
            let title = providers::label(provider);
            let mut group = stack().gap_1().child(label(title, MUTED).px_2().pt_2());
            match listing {
                Listing::Loading => {
                    loading = true;
                    group = group.child(label("Loading…", MUTED).px_2());
                }
                Listing::Failed(error) => {
                    if !query.is_empty() {
                        continue;
                    }
                    group = group.child(
                        div()
                            .text_color(rgb(MUTED))
                            .text_size(px(12.))
                            .px_2()
                            .child(error.clone()),
                    )
                }
                Listing::Ready(models) => {
                    let mut found = self.matches(models, provider, &query, false).peekable();
                    if found.peek().is_none() {
                        continue;
                    }
                    for model in found.by_ref().take(SHOWN) {
                        group = group.child(self.model_row(
                            n,
                            provider,
                            model,
                            false,
                            cx,
                            pick.clone(),
                        ));
                        n += 1;
                    }
                    let rest = found.count();
                    if rest > 0 {
                        group = group
                            .child(label(format!("{rest} more. Type to find one."), MUTED).px_2());
                    }
                }
            }
            list = list.child(group);
        }
        if n == 0 && !loading {
            list = list.child(label("No matching models", MUTED).px_2())
        }
        list
    }
}

fn matches<'a>(
    models: &'a [ServedModel],
    provider: &'a str,
    query: &'a str,
) -> impl Iterator<Item = &'a ServedModel> {
    let provider_match =
        provider.contains(query) || providers::label(provider).to_lowercase().contains(query);
    models.iter().filter(move |m| {
        provider_match
            || m.id.to_lowercase().contains(query)
            || m.name.to_lowercase().contains(query)
    })
}
