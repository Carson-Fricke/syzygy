//! User defaults for new chats and the location of application files.
use super::*;
use syzygy_app_definitions::agents;

impl Desktop {
    pub(super) fn update_preferences(
        &mut self,
        update: impl FnOnce(&mut Preferences),
        cx: &mut Context<Self>,
    ) {
        let page = &mut self.settings_page;
        match self.home.change_preferences(update) {
            Ok(prefs) => {
                page.prefs = prefs;
                page.error = None;
            }
            Err(e) => page.error = Some(e.to_string()),
        }
        cx.notify()
    }

    pub(super) fn user_settings(&self, cx: &mut Context<Self>) -> Div {
        let prefs = &self.settings_page.prefs;
        let mut modes = row().flex_wrap().gap_1();
        for (i, (id, name)) in std::iter::once((None, "Agent default"))
            .chain(
                agents::PERMISSIONS
                    .into_iter()
                    .map(|(_, id, name)| (Some(id), name)),
            )
            .enumerate()
        {
            modes = modes.child(
                Button::new(("settings-mode", i))
                    .small()
                    .label(name)
                    .selected(prefs.permissions.as_deref() == id)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.update_preferences(|p| p.permissions = id.map(Into::into), cx)
                    })),
            );
        }
        let mut profiles = row().flex_wrap().gap_1();
        for (i, id) in std::iter::once(None)
            .chain(syzygy_harness::profiles::names().map(Some))
            .enumerate()
        {
            let label = id
                .as_deref()
                .map_or("Automatic", agents::harness_name)
                .to_owned();
            profiles = profiles.child(
                Button::new(("settings-profile", i))
                    .small()
                    .label(label)
                    .selected(prefs.harness == id)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.update_preferences(|p| p.harness = id.clone(), cx)
                    })),
            );
        }
        let folder = Button::new("show-settings-folder")
            .small()
            .icon(IconName::FolderOpen)
            .label("Show in file manager")
            .on_click(cx.listener(|this, _, _, cx| cx.reveal_path(&this.home.directory)));
        let defaults = "Saved agent settings and explicit launch options take precedence. Existing conversations keep their settings.";
        // Only Windows has a sound to play so far.
        let sound = cfg!(windows).then(|| {
            row().debug_selector(|| "completion-sound".into()).child(
                Switch::new("completion-sound")
                    .checked(prefs.completion_sound)
                    .label("Play a sound when a chat finishes")
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        let on = *on;
                        this.update_preferences(|p| p.completion_sound = on, cx)
                    })),
            )
        });
        let unread = "A blue dot in the sidebar marks a chat that finished while you were away from the end of its transcript.";
        stack()
            .gap_5()
            .p_6()
            .child(heading("New chats"))
            .child(note(defaults))
            .child(field("Permissions", modes))
            .child(field("Harness", profiles))
            .child(rule())
            .child(heading("Finished chats"))
            .child(note(unread))
            .children(sound)
            .child(rule())
            .child(heading("Application files"))
            .child(field(
                "Syzygy home",
                note(self.home.directory.display().to_string()),
            ))
            .child(field(
                "Agent catalog",
                note(self.home.catalog.display().to_string()),
            ))
            .child(row().child(folder))
    }
}
