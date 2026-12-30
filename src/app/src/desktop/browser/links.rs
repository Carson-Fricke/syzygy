//! Resolve transcript links in the sending pane's workspace. A click never
//! launches a local file through its Windows shell association.
use super::{
    preview::{self, Document, Preview},
    *,
};
use runtime::workspace::Workspace;
use std::path::{Path, PathBuf};
use url::Url;

enum Target {
    Web(String),
    Reveal(PathBuf),
    Page(Document, String),
}

enum Action {
    Open(Location),
    Reveal(PathBuf),
}

fn resolve(root: &Path, raw: &str) -> Result<Target> {
    let link = raw.trim();
    if link.starts_with("//") {
        return Err("Network paths cannot be opened from a chat.".into());
    }
    if link.split_once(':').is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    }) {
        return Ok(Target::Web(http_url(link).map_err(|e| e.message)?.into()));
    }
    let at = link.find(['?', '#']).unwrap_or(link.len());
    let (path, suffix) = link.split_at(at);
    let name = if path
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("file:"))
    {
        let url = Url::parse(path)?;
        if url.host_str().is_some() {
            return Err("Only local files can be opened from a chat.".into());
        }
        url.to_file_path().map_err(|_| "Invalid file link.")?
    } else {
        let decoded = preview::decode(path)?;
        let path = decoded
            .strip_prefix('/')
            .filter(|s| s.as_bytes().get(1) == Some(&b':'))
            .unwrap_or(&decoded);
        PathBuf::from(path)
    };
    let path = name.to_str().ok_or("Invalid path.")?;
    if path.is_empty()
        || path.starts_with(['\\', '/'])
        || path.contains('\0')
        || path.split_once(':').is_some_and(|(drive, tail)| {
            drive.len() != 1 || !tail.starts_with(['/', '\\']) || tail.contains(':')
        })
    {
        return Err("Use a local workspace path or an HTTP(S) link.".into());
    }
    let workspace = Workspace::new(root)?;
    let path = workspace.resolve(path)?;
    if !path.exists() {
        return Err(format!(
            "Could not find {} in this workspace.",
            workspace.relative(&path)
        )
        .into());
    }
    if preview::is_html(&path) && path.is_file() {
        preview::check_entry(&path)?;
        Ok(Target::Page(Document::File(path), suffix.into()))
    } else {
        Ok(Target::Reveal(path))
    }
}

impl Desktop {
    pub(in crate::desktop) fn open_link(
        &mut self,
        at: Id,
        raw: &str,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(&at) else {
            return;
        };
        let index = tab.page.index;
        let link = raw.trim();
        if link
            .get(..7)
            .is_some_and(|s| s.eq_ignore_ascii_case("mailto:"))
            || (w.modifiers().control && http_url(link).is_ok())
        {
            cx.open_url(link);
            return;
        }
        let root = self.workspaces[self.chats[index].workspace].path.clone();
        let raw = link.to_owned();
        self.open_target(at, move || resolve(&root, &raw), w, cx);
    }

    pub(in crate::desktop) fn preview_html(
        &mut self,
        at: Id,
        html: SharedString,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_target(
            at,
            move || Ok(Target::Page(Document::Inline(html), String::new())),
            w,
            cx,
        );
    }

    fn open_target(
        &mut self,
        at: Id,
        target: impl FnOnce() -> Result<Target> + Send + 'static,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(&at) else {
            return;
        };
        let chat = tab.page.index;
        let events = self.browser.events.clone();
        let previews: Vec<_> = self
            .tabs
            .values()
            .filter(|t| t.page.index == chat)
            .filter_map(|t| t.browser.as_ref()?.preview.clone())
            .collect();
        // Path resolution and the loopback listener must never stall painting.
        let task = cx.background_spawn(async move {
            Ok::<_, String>(match target().map_err(|e| e.to_string())? {
                Target::Page(doc, suffix) => {
                    let preview = match previews.into_iter().find(|p| p.document == doc) {
                        Some(preview) => preview,
                        None => Preview::start(doc, events).map_err(|e| e.to_string())?,
                    };
                    let mut url = Url::parse(&preview.entry).expect("preview URL");
                    if !suffix.is_empty() {
                        url = url.join(&suffix).map_err(|e| e.to_string())?;
                    }
                    Action::Open(Location {
                        url: url.into(),
                        preview: Some(preview),
                    })
                }
                Target::Web(url) => Action::Open(url.into()),
                Target::Reveal(path) => Action::Reveal(path),
            })
        });
        cx.spawn_in(w, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, w, cx| {
                if this.tabs.get(&at).is_none_or(|t| t.page.index != chat) {
                    return;
                }
                match result {
                    Ok(Action::Open(location)) => this.show_link(at, location, w, cx),
                    Ok(Action::Reveal(path)) => cx.reveal_path(&path),
                    Err(message) => w.open_dialog(cx, move |dialog, _, _| {
                        dialog
                            .title("Couldn’t open link")
                            .alert()
                            .child(message.clone())
                    }),
                }
            });
        })
        .detach();
    }

    fn show_link(&mut self, at: Id, location: Location, w: &mut Window, cx: &mut Context<Self>) {
        let chat = self.tabs[&at].page.index;
        if let Some(pane) = self.embedded_browser(at)
            && pane.url == location.url
        {
            self.focus_tab(at, cx);
            return;
        }
        for id in self.layout.ids() {
            let tab = &self.tabs[&id];
            let Some(pane) = tab.browser.as_ref().filter(|_| tab.page.index == chat) else {
                continue;
            };
            if pane.url == location.url {
                self.open_tab(id, w, cx);
                return;
            }
        }
        if location
            .preview
            .as_ref()
            .is_some_and(|p| matches!(p.document, Document::Inline(_)))
        {
            self.remove_embedded(at);
            self.make_browser(at, location, Some(at), w, cx);
            self.focus_tab(at, cx);
        } else {
            self.open_beside_chat(at, location, w, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Target, resolve};
    use tempfile::tempdir;

    #[test]
    fn links_never_launch_programs_or_leave_the_workspace() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("project");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(dir.path().join("private.html"), "private").unwrap();
        std::fs::write(workspace.join("install.cmd"), "echo off").unwrap();
        assert!(matches!(
            resolve(&workspace, "install.cmd"),
            Ok(Target::Reveal(_))
        ));
        assert!(matches!(
            resolve(&workspace, "http://localhost:3000/demo#intro"),
            Ok(Target::Web(_))
        ));
        for link in [
            "javascript:alert(1)",
            "data:text/html,abc",
            "file://host/share/demo.html",
            "../private.html",
            "%2e%2e%2fprivate.html",
            "missing.html",
            "//host/share",
        ] {
            assert!(resolve(&workspace, link).is_err(), "{link}");
        }
    }
}
