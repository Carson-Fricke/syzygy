//! Desktop completion hooks always require an explicit operator decision.
use super::*;

impl Desktop {
    pub(in crate::desktop) fn offer_hooks(
        &self,
        index: usize,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        let cwd = self.workspaces[self.chats[index].workspace].path.clone();
        let hooks = match self.home.hooks() {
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
            for (name, hook) in hooks.into_iter().filter(|(_, h)| !h.disabled) {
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
