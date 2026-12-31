//! Draft lifetime, validation, saving and form controls for catalog definitions.
use super::*;

pub(super) struct Draft {
    original: Option<Item>,
    pub(super) name: Entity<InputState>,
    pub(super) body: Entity<InputState>,
    pub(super) server: Option<server::ServerForm>,
    pub(super) hook: Option<HookEvent>,
    initial: String,
}

impl Draft {
    pub(super) fn dirty(&self, cx: &App) -> bool {
        self.contents(cx).as_deref().ok() != Some(self.initial.as_str())
            || self.original.is_none() && !self.name.read(cx).value().is_empty()
    }

    fn contents(&self, cx: &App) -> crate::Result<String> {
        if let Some(event) = self.hook {
            return hooks::encode(event, &self.body.read(cx).value());
        }
        match &self.server {
            Some(server) => server.encode(cx),
            None => Ok(self.body.read(cx).value().to_string()),
        }
    }
}

pub(super) fn template(section: Section) -> String {
    use serde_json::json;
    let value = match section {
        Section::Plugins => {
            json!({"skills":{"review":"Review the change and report actionable findings."}})
        }
        Section::Servers => json!({"url":"https://example.org/mcp","allowed_tools":[]}),
        Section::Hooks => json!({"argv":[""]}),
        Section::Workflows => {
            json!({"version":"1","initial":"review","phases":[{"name":"review","agent":"primary","assignment":"Review the request.","routes":{"submit":["done"]}},{"name":"done","outcome":"completed"}]})
        }
        _ => return String::new(),
    };
    serde_json::to_string_pretty(&value).unwrap_or_default()
}

impl Desktop {
    pub(super) fn start_definition(
        &mut self,
        create: bool,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page = &mut self.settings_page;
        let section = page.section;
        let item = (!create).then(|| page.item().cloned()).flatten();
        if section == Section::Agents {
            self.open_editor(item.map(|i| i.key), w, cx);
            return;
        }
        let mut initial = item
            .as_ref()
            .map_or_else(|| template(section), |i| i.content.clone());
        let name = cx.new(|cx| InputState::new(w, cx).placeholder("Name"));
        let hook = (section == Section::Hooks).then(|| {
            item.as_ref()
                .and_then(|item| item.hook_event)
                .unwrap_or(HookEvent::UserInput)
        });
        let (server, body) = if section == Section::Servers {
            let form = match server::ServerForm::new(item.as_ref(), w, cx) {
                Ok(f) => f,
                Err(e) => {
                    page.error = Some(e.to_string());
                    cx.notify();
                    return;
                }
            };
            initial = form.encode(cx).unwrap_or_default();
            let focus = if form.remote {
                form.url.clone()
            } else {
                form.command.clone()
            };
            (Some(form), focus)
        } else {
            let source = if let Some(event) = hook {
                let definition: serde_json::Value =
                    serde_json::from_str(&initial).expect("validated hook");
                let argv = serde_json::to_string_pretty(&definition["argv"]).expect("JSON array");
                initial = hooks::encode(event, &argv).expect("validated arguments");
                argv
            } else {
                initial.clone()
            };
            let body = cx.new(|cx| {
                InputState::new(w, cx).auto_grow(if hook.is_some() { 4 } else { 10 }, 28)
            });
            body.update(cx, |input, cx| input.set_value(source, w, cx));
            (None, body)
        };
        let original = item.filter(|item| item.editable);
        let focus = if original.is_some() { &body } else { &name };
        focus.update(cx, |input, cx| input.focus(w, cx));
        page.draft = Some(Draft {
            original,
            name,
            body,
            server,
            hook,
            initial,
        });
        page.error = None;
        page.message = None;
        cx.notify()
    }

    pub(super) fn save_definition(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let page = &mut self.settings_page;
        let Some(d) = &page.draft else { return };
        let key = d
            .original
            .as_ref()
            .map(|i| i.key.clone())
            .unwrap_or_else(|| d.name.read(cx).value().trim().to_string());
        let result = d.contents(cx).and_then(|text| {
            self.home
                .save_item(page.section, d.original.as_ref(), &key, &text)
        });
        match result {
            Ok(()) => {
                page.draft = None;
                page.discard = false;
                w.focus(&page.focus);
                self.reload_settings(Some(key), cx);
                self.settings_page.message = Some("Saved".into());
            }
            Err(e) => page.error = Some(e.to_string()),
        }
        cx.notify()
    }

    pub(super) fn definition_editor(&self, d: &Draft, cx: &mut Context<Self>) -> Div {
        let section = self.settings_page.section;
        let title = d
            .original
            .as_ref()
            .map(|i| format!("Edit {}", i.title))
            .unwrap_or_else(|| create_label(section).unwrap_or("New item").to_string());
        let destination = if section == Section::Skills {
            if let Some(item) = &d.original {
                self.home.skill_path(&item.key)
            } else {
                self.home.directory.join("skills")
            }
        } else {
            self.home.directory.join(section.file())
        };
        let mut form = stack()
            .p_5()
            .gap_4()
            .child(heading(title))
            .child(note(description(section)));
        if d.original.is_none() {
            form = form.child(field("Name", Input::new(&d.name)))
        }
        if let Some(server) = &d.server {
            form = form.child(server.fields(cx));
        } else if let Some(event) = d.hook {
            form = form.child(self.hook_fields(event, cx)).child(field(
                "Command and arguments · JSON array",
                Input::new(&d.body),
            ));
        } else {
            form = form.child(field(
                if section == Section::Skills {
                    "Instructions"
                } else {
                    "Definition · JSON"
                },
                Input::new(&d.body),
            ));
        }
        form = form.child(note(destination.display().to_string()));
        stack()
            .size_full()
            .child(scroll("settings-fields", form))
            .child(
                row()
                    .p_3()
                    .gap_2()
                    .justify_end()
                    .border_t_1()
                    .border_color(rgb(LINE))
                    .child(
                        Button::new("settings-cancel")
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, w, cx| this.settings_back(w, cx))),
                    )
                    .child(
                        Button::new("settings-save")
                            .small()
                            .primary()
                            .label("Save")
                            .on_click(cx.listener(|this, _, w, cx| this.save_definition(w, cx))),
                    ),
            )
    }
}
