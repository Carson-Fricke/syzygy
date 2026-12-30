//! Message hooks require opt-in when enabled. Completion commands require
//! a decision each time they are offered.
use super::*;

pub(super) fn encode(event: HookEvent, source: &str) -> crate::Result<String> {
    let argv: Vec<String> = serde_json::from_str(source)?;
    Ok(serde_json::json!({"event":event,"argv":argv}).to_string())
}

pub(super) fn help(event: HookEvent) -> Div {
    if event == HookEvent::AfterRun {
        return note(
            "Runs in the workspace after a successful desktop run, with approval each time. No message text is supplied.",
        );
    }
    let example = if event == HookEvent::UserInput {
        r#"{"event":"user_input","text":"Hello"}"#
    } else {
        r#"{"event":"model_output","text":"Hello"}"#
    };
    stack().gap_2().p_3().rounded_md().bg(rgb(PANEL))
        .child(note("Runs automatically in your Syzygy home for desktop and terminal chats. Enabled commands run in name order. The next command receives the previous result."))
        .child(label("Standard input", TEXT))
        .child(note(example).font_family(".SystemMonoFont"))
        .child(label("Return one JSON decision on standard output", TEXT))
        .child(note(r#"{"action":"pass"}"#).font_family(".SystemMonoFont"))
        .child(note(r#"{"action":"replace","text":"Updated text"}"#).font_family(".SystemMonoFont"))
        .child(note(r#"{"action":"block"}"#).font_family(".SystemMonoFont"))
        .child(note("Errors, invalid decisions and timeouts block delivery. Each command has 10 seconds and a 1 MiB limit per stream."))
}

impl Desktop {
    pub(super) fn hook_fields(&self, event: HookEvent, cx: &mut Context<Self>) -> Div {
        let mut choices = row().gap_1().flex_wrap();
        for (i, (kind, title)) in [
            (HookEvent::UserInput, "User input"),
            (HookEvent::ModelOutput, "Model output"),
            (HookEvent::AfterRun, "After run"),
        ]
        .into_iter()
        .enumerate()
        {
            choices = choices.child(
                Button::new(("hook-event", i))
                    .small()
                    .selected(kind == event)
                    .label(title)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(draft) = &mut this.settings_page.draft {
                            draft.hook = Some(kind);
                            cx.notify();
                        }
                    })),
            );
        }
        stack()
            .gap_2()
            .child(field("Event", choices))
            .child(note(event.description()))
            .child(help(event))
    }

    pub(super) fn confirm_hook(&self, item: Item, w: &mut Window, cx: &mut Context<Self>) {
        let detail = format!(
            "{}\n\nThis command receives message text and can change or block it in all desktop and terminal chats. It runs automatically with your user permissions. Enable only commands you trust.\n\n{}",
            item.summary, item.content
        );
        let answer = w.prompt(
            PromptLevel::Warning,
            &format!("Enable “{}”?", item.key),
            Some(&detail),
            &["Cancel", "Enable hook"],
            cx,
        );
        cx.spawn_in(w, async move |this, cx| {
            if !matches!(answer.await, Ok(1)) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                let page = &this.settings_page;
                if page.section != Section::Hooks
                    || page.item() != Some(&item)
                    || page.draft.is_some()
                {
                    return;
                }
                match this.home.toggle(Section::Hooks, &item) {
                    Ok(()) => this.reload_settings(None, cx),
                    Err(error) => {
                        this.settings_page.error = Some(error.to_string());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(in crate::desktop) fn offer_hooks(
        &self,
        index: usize,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        let cwd = self.workspaces[self.chats[index].workspace].path.clone();
        let hooks = match self.home.hooks(HookEvent::AfterRun) {
            Ok(hooks) => hooks,
            Err(e) => {
                let _prompt = w.prompt(
                    PromptLevel::Warning,
                    "Could not read desktop hooks",
                    Some(&e.to_string()),
                    &["OK"],
                    cx,
                );
                return;
            }
        };
        if hooks.is_empty() {
            return;
        }
        cx.spawn_in(w, async move |this, cx| {
            for (name, hook) in hooks {
                let argv = hook.argv;
                let detail = format!(
                    "Workspace  {}\nCommand  {}",
                    cwd.display(),
                    serde_json::json!(argv)
                );
                let Ok(response) = this.update_in(cx, |_, w, cx| {
                    w.prompt(
                        PromptLevel::Warning,
                        &format!("Run completion hook “{name}”?"),
                        Some(&detail),
                        &["Skip", "Run once"],
                        cx,
                    )
                }) else {
                    return;
                };
                if !matches!(response.await, Ok(1)) {
                    continue;
                }
                let store = store.clone();
                let dir = cwd.clone();
                let key = name.clone();
                let outcome = cx
                    .background_executor()
                    .spawn(async move { store.run_approved_hook(&key, &argv, &dir) })
                    .await;
                if let Err(e) = outcome {
                    let _ = this.update_in(cx, |_, w, cx| {
                        let _prompt = w.prompt(
                            PromptLevel::Warning,
                            &format!("Hook “{name}” failed"),
                            Some(&e),
                            &["OK"],
                            cx,
                        );
                    });
                }
            }
        })
        .detach();
    }
}
