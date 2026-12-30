use super::*;

impl Desktop {
    fn settings_list(&self, wide: bool, cx: &mut Context<Self>) -> Div {
        let page = &self.settings_page;
        let section = page.section;
        let grid = page.grid();
        let mut modes = row().gap_1().rounded_md().bg(rgb(PANEL)).p_1();
        for (i, (active, title)) in [(false, "List"), (true, "Grid")].into_iter().enumerate() {
            modes = modes.child(
                Button::new(("settings-view", i))
                    .xsmall()
                    .ghost()
                    .label(title)
                    .selected(active == grid)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.update_preferences(
                            |prefs| {
                                if active {
                                    prefs.grids.insert(section.title().into());
                                } else {
                                    prefs.grids.remove(section.title());
                                }
                            },
                            cx,
                        );
                    })),
            );
        }
        let mut list = stack().gap_1().p_2();
        let cols = if grid { 2 } else { 1 };
        for (n, chunk) in page.items.chunks(cols).enumerate() {
            let mut line = div().flex().gap_1().w_full();
            for (col, item) in chunk.iter().enumerate() {
                let i = n * cols + col;
                let selected = page.selected.get(&section) == Some(&item.key);
                let key = item.key.clone();
                let info = match item.enabled {
                    Some(on) => format!("{}  ·  {}", item.source, if on { "On" } else { "Off" }),
                    None => item.source.clone(),
                };
                let tone = if selected { 0xbeb4fe } else { TEXT };
                let badge = row()
                    .size(px(27.))
                    .flex_none()
                    .justify_center()
                    .rounded_md()
                    .bg(rgb(if selected { 0x484063 } else { HOVER }))
                    .child(icon(symbol(section), 15.).text_color(rgb(tone)));
                let cell = div()
                    .id(("settings-item", i))
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .p_2()
                    .when(grid, |el| el.flex_col().border_1().border_color(rgb(LINE)))
                    .when(!grid, |el| el.items_center())
                    .rounded_lg()
                    .cursor_pointer()
                    .when(selected, |el| {
                        el.bg(rgb(0x312e43)).border_color(rgb(0x675b9a))
                    })
                    .when(!selected, |el| el.hover(|s| s.bg(rgb(PANEL))))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let p = &mut this.settings_page;
                        p.selected.insert(section, key.clone());
                        p.expanded = !wide;
                        p.message = None;
                        cx.notify();
                    }))
                    .child(badge)
                    .child(
                        stack()
                            .min_w_0()
                            .flex_1()
                            .child(
                                label(item.title.clone(), tone)
                                    .text_size(px(13.))
                                    .truncate(),
                            )
                            .child(label(info, MUTED).truncate()),
                    );
                line = line.child(cell);
            }
            if chunk.len() < cols {
                line = line.child(div().flex_1())
            }
            list = list.child(line);
        }
        stack()
            .h_full()
            .min_h_0()
            .when(wide, |s| {
                s.w(px(if grid { 290. } else { 256. }))
                    .flex_none()
                    .border_r_1()
                    .border_color(rgb(LINE))
            })
            .when(!wide, |s| s.flex_1())
            .child(
                row()
                    .px_3()
                    .pt_3()
                    .justify_between()
                    .child(label(format!("All  ·  {}", page.items.len()), MUTED))
                    .child(modes),
            )
            .child(scroll(("settings-list", section as usize), list))
    }

    fn settings_detail(&self, item: &Item, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let p = &self.settings_page;
        let section = p.section;
        let mut title = row()
            .items_start()
            .gap_3()
            .child(
                row()
                    .size(px(38.))
                    .rounded_lg()
                    .bg(rgb(0x253e38))
                    .justify_center()
                    .flex_none()
                    .child(icon(symbol(section), 20.).text_color(rgb(0x89d6bc))),
            )
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .child(heading(item.title.clone()))
                    .child(note(item.source.clone())),
            );
        if !p.expanded {
            title = title.child(
                Button::new("settings-expand")
                    .small()
                    .ghost()
                    .icon(IconName::Maximize)
                    .tooltip("Open full page")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.settings_page.expanded = true;
                        cx.notify()
                    })),
            )
        }
        let mut actions = row().flex_wrap().gap_2().justify_between();
        if let Some(on) = item.enabled {
            actions = actions.child(
                Switch::new("settings-enabled")
                    .checked(on)
                    .label(if on { "Enabled" } else { "Disabled" })
                    .on_click(cx.listener(|this, _, window, cx| {
                        let p = &mut this.settings_page;
                        if let Some(item) = p.item() {
                            if item.enabled == Some(false)
                                && matches!(
                                    item.hook_event,
                                    Some(HookEvent::UserInput | HookEvent::ModelOutput)
                                )
                            {
                                let item = item.clone();
                                this.confirm_hook(item, window, cx);
                                return;
                            }
                            match this.home.toggle(p.section, item) {
                                Ok(()) => this.reload_settings(None, cx),
                                Err(error) => {
                                    p.error = Some(error.to_string());
                                    cx.notify()
                                }
                            }
                        }
                    })),
            );
        }
        if item.editable || section == Section::Skills {
            actions = actions.child(
                Button::new("settings-edit")
                    .small()
                    .label(if item.editable { "Edit" } else { "Copy & edit" })
                    .on_click(cx.listener(|this, _, w, cx| this.start_definition(false, w, cx))),
            );
        }
        let mut detail = stack()
            .p_5()
            .gap_4()
            .child(title)
            .when(section == Section::Tools, |el| {
                el.child(
                    div()
                        .debug_selector(|| "tool-description".into())
                        .child(item.content.clone()),
                )
                .child(note(format!("Grant ID · {}", item.key)))
            })
            .child(note(item.summary.clone()))
            .child(actions);
        if matches!(section, Section::Skills | Section::Tools) {
            detail = detail
                .child(note(
                    "Applies to new chats. Enabling leaves agent grants unchanged.",
                ))
                .child(
                    row().child(
                        Button::new("settings-agent-access")
                            .small()
                            .ghost()
                            .icon(IconName::Bot)
                            .label("Manage agents")
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.settings_section(Section::Agents, w, cx)
                            })),
                    ),
                );
        }
        if let Some(event) = item.hook_event {
            detail = detail.child(hooks::help(event));
        }
        if section == Section::Tools && item.key == "shell" {
            detail = detail.child(
                row().child(
                    Button::new("manage-servers")
                        .small()
                        .icon(symbol(Section::Servers))
                        .label("Manage MCP servers")
                        .on_click(cx.listener(|this, _, w, cx| {
                            this.settings_section(Section::Servers, w, cx)
                        })),
                ),
            );
        }
        if section == Section::Servers {
            let grant = Button::new("view-command-grant")
                .small()
                .icon(symbol(Section::Tools))
                .label("View Run commands")
                .on_click(cx.listener(|this, _, w, cx| {
                    this.settings_page
                        .selected
                        .insert(Section::Tools, "shell".into());
                    this.settings_section(Section::Tools, w, cx);
                    this.settings_page.expanded = w.viewport_size().width < px(SPLIT_WIDTH);
                }));
            detail = detail.child(note(
                "MCP access uses the agent’s Run commands grant. Enabling allows connections on the next approved call."
            )).child(row().child(grant));
            if let Ok(server) = serde_json::from_str::<serde_json::Value>(&item.content) {
                let tools = match server["allowed_tools"].as_array().map(Vec::as_slice) {
                    None => "All server tools".to_owned(),
                    Some([]) => "Resources only".to_owned(),
                    Some(names) => names
                        .iter()
                        .filter_map(|n| n.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                };
                detail = detail
                    .child(rule())
                    .child(field(
                        "Transport",
                        note(if server["url"].is_string() {
                            "Streamable HTTP"
                        } else {
                            "Local process · stdio"
                        }),
                    ))
                    .child(field("Tool access", note(tools)));
            }
        }
        if !item.content.is_empty() && !matches!(section, Section::Servers | Section::Tools) {
            let caption = match section {
                Section::Skills | Section::Agents => "Instructions",
                _ => "Definition",
            };
            detail = detail
                .child(rule())
                .child(label(caption, TEXT).text_size(px(14.)))
                .child(
                    div()
                        .text_size(px(13.))
                        .line_height(px(21.))
                        .when(
                            section != Section::Skills && section != Section::Agents,
                            |s| s.font_family(".SystemMonoFont"),
                        )
                        .map(|container| {
                            if section == Section::Skills {
                                container.debug_selector(|| "skill-markdown".into()).child(
                                    gpui_component::text::TextView::markdown(
                                        SharedString::from(format!("skill-{}", item.key)),
                                        item.content.clone(),
                                        window,
                                        cx,
                                    )
                                    .selectable(true)
                                    .w_full()
                                    .min_w_0(),
                                )
                            } else {
                                container.child(item.content.clone())
                            }
                        }),
                );
        }
        if item.source == "Personal" {
            let path = match section {
                Section::Skills => self.home.skill_path(&item.key),
                Section::Agents => self.home.catalog.clone(),
                _ => self.home.directory.join(section.file()),
            };
            detail = detail.child(rule()).child(note(path.display().to_string()));
        }
        detail
    }

    pub(super) fn collection(
        &self,
        wide: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let page = &self.settings_page;
        let section = page.section;
        let mut head = row()
            .px_5()
            .py_3()
            .gap_2()
            .border_b_1()
            .border_color(rgb(LINE))
            .child(heading(section.title()).flex_1());
        if page.expanded {
            head = head.child(
                Button::new("settings-all")
                    .small()
                    .ghost()
                    .icon(IconName::ArrowLeft)
                    .label("All items")
                    .on_click(cx.listener(|this, _, w, cx| this.settings_back(w, cx))),
            );
        } else if let Some(title) = create_label(section) {
            head = head.child(
                Button::new("settings-create")
                    .small()
                    .primary()
                    .label(title)
                    .icon(IconName::Plus)
                    .on_click(cx.listener(|this, _, w, cx| this.start_definition(true, w, cx))),
            );
        }
        let mut area = div().flex().flex_1().min_h_0();
        if page.items.is_empty() {
            let empty = stack()
                .max_w(px(550.))
                .p_6()
                .gap_3()
                .child(heading(format!(
                    "No {} yet",
                    section.title().to_lowercase()
                )))
                .child(note(description(section)))
                .child(note(
                    self.home
                        .directory
                        .join(section.file())
                        .display()
                        .to_string(),
                ));
            area = area.child(scroll("settings-empty", empty));
        } else {
            if !page.expanded {
                area = area.child(self.settings_list(wide, cx))
            }
            if (wide || page.expanded)
                && let Some(item) = page.item()
            {
                area = area.child(stack().flex_1().min_w_0().child(scroll(
                    SharedString::from(format!("settings-detail-{}-{}", section.title(), item.key)),
                    self.settings_detail(item, window, cx),
                )));
            }
        }
        stack().size_full().child(head).child(area)
    }
}
