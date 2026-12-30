use super::*;
use crate::{
    ChatOptions,
    desktop::{Startup, workspace_tests::mount_desktop},
    support,
};
use core::prelude::v1::test;
use std::fs;
use tempfile::tempdir;

#[test]
fn preferences_persist_without_rewriting_the_catalog_or_project() {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    home.save_item(Section::Skills, None, "review", "First")
        .unwrap();
    let item = home
        .items(Section::Skills)
        .unwrap()
        .into_iter()
        .find(|i| i.key == "review")
        .unwrap();
    let path = home.skill_path("review");
    assert_eq!(path, dir.path().join("skills/review/SKILL.md"));
    fs::write(path.parent().unwrap().join("notes.txt"), "retained").unwrap();
    home.save_item(Section::Skills, Some(&item), "review", "Second")
        .unwrap();
    assert!(
        home.save_item(Section::Skills, Some(&item), "review", "Third")
            .is_err()
    );
    assert_eq!(home.skills().unwrap()["review"], "Second");
    assert_eq!(
        fs::read_to_string(path.parent().unwrap().join("notes.txt")).unwrap(),
        "retained"
    );
    assert!(
        home.save_item(Section::Skills, None, "../escape", "Invalid")
            .is_err()
    );
    fs::write(dir.path().join("skills/flat.md"), "Flat").unwrap();
    let flat = home
        .items(Section::Skills)
        .unwrap()
        .into_iter()
        .find(|i| i.key == "flat")
        .unwrap();
    home.save_item(Section::Skills, Some(&flat), "flat", "Updated")
        .unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("skills/flat.md")).unwrap(),
        "Updated"
    );

    home.toggle(Section::Skills, &item).unwrap();
    let command = home
        .items(Section::Tools)
        .unwrap()
        .into_iter()
        .find(|i| i.key == "shell")
        .unwrap();
    home.toggle(Section::Tools, &command).unwrap();
    home.change_preferences(|p| {
        p.permissions = Some("ask".into());
        p.grids.insert("Skills".into());
    })
    .unwrap();
    let mut a = agents::Agent::plain("chatgpt", "test");
    a.skills = vec!["review".into(), "flat".into()];
    a.tools = Some(vec!["shell".into(), "read-files".into()]);
    let prefs = support::home(dir.path()).preferences().unwrap();
    prefs.apply(Some("primary"), &mut a).unwrap();
    assert_eq!(a.permissions.as_deref(), Some("ask"));
    assert_eq!(a.skills, ["flat"]);
    assert_eq!(a.tools.unwrap(), ["read-files"]);
    assert!(prefs.grids.contains("Skills"));
    assert!(!home.catalog.exists());
}

#[test]
fn packages_hooks_and_servers_require_opt_in_after_edits() {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    for section in [Section::Plugins, Section::Servers, Section::Hooks] {
        let text = if section == Section::Hooks {
            serde_json::json!({"argv":[std::env::current_exe().unwrap(),"--version"]}).to_string()
        } else {
            template(section)
        };
        home.save_item(section, None, "sample", &text).unwrap();
        let item = home.items(section).unwrap().remove(0);
        assert_eq!(item.enabled, Some(false));
        home.toggle(section, &item).unwrap();
        let active = home.items(section).unwrap().remove(0);
        assert_eq!(active.enabled, Some(true));
        if section == Section::Plugins {
            assert!(home.skills().unwrap().contains_key("sample/review"))
        }
        assert!(home.toggle(section, &item).is_err());
        home.save_item(section, Some(&active), "sample", &text)
            .unwrap();
        assert_eq!(home.items(section).unwrap()[0].enabled, Some(false));
    }
    assert!(!home.skills().unwrap().contains_key("sample/review"));
    assert!(
        home.save_item(Section::Servers, None, "bad", r#"{"command":"relative"}"#)
            .is_err()
    );
    assert!(
        home.save_item(Section::Hooks, None, "bad", r#"{"argv":[]}"#)
            .is_err()
    );
    assert!(
        home.save_item(Section::Workflows, None, "bad", "{}")
            .is_err()
    );
}

#[test]
fn settings_definitions_feed_new_chats_and_preserve_workflow_bindings() {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let mut saved = crate::catalog::Agents::default();
    let mut primary = saved.primary();
    primary.skills.push("example/review".into());
    saved.agents.insert("primary".into(), primary);
    saved.save(&home.catalog).unwrap();
    home.save_item(
        Section::Plugins,
        None,
        "example",
        &template(Section::Plugins),
    )
    .unwrap();
    let options = ChatOptions::default();
    let agent = || options.agent(&home, || unreachable!()).unwrap().1;
    assert!(agent().skills.is_empty());
    home.toggle(Section::Plugins, &home.items(Section::Plugins).unwrap()[0])
        .unwrap();
    assert_eq!(agent().skills, ["example/review"]);
    assert!(agent().definition(Some("primary")).is_ok());
    home.save_item(
        Section::Workflows,
        None,
        "review",
        &template(Section::Workflows),
    )
    .unwrap();
    assert!(home.workflows().unwrap().contains_key("review"));
    assert_eq!(
        crate::catalog::Agents::load(&home.catalog).unwrap(),
        Some(saved)
    );
    let store = support::chats_with(&home);
    assert!(store.run_approved_hook("removed", &[], dir.path()).is_err());
}

#[gpui::test]
fn settings_replaces_the_workspace_and_preserves_the_draft(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    let options = ChatOptions {
        workspace: dir.path().to_owned(),
        ..Default::default()
    };
    let start = Startup::load(home, options, None, store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.update(|w, cx| view.update(cx, |d, cx| d.set_input("keep me".into(), w, cx)));
    cx.run_until_parked();
    cx.simulate_resize(size(px(1140.), px(780.)));
    cx.run_until_parked();
    let open = cx.debug_bounds("open-settings").unwrap();
    cx.simulate_click(open.center(), Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |d, _| {
        assert!(d.settings_page.open, "Settings button bounds {open:?}")
    });
    // GPUI keeps debug bounds from previous frames. Check the visible
    // page's actual dimensions rather than testing a stale sidebar selector.
    assert_eq!(
        cx.debug_bounds("settings-window").unwrap().size,
        size(px(1140.), px(780.))
    );
    for section in Section::ALL {
        let pos = cx.debug_bounds(section.title()).unwrap();
        cx.simulate_click(pos.center(), Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |d, _| {
            assert_eq!(d.settings_page.section, section);
            assert!(
                d.settings_page.error.is_none(),
                "{:?}",
                d.settings_page.error
            );
        });
    }
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.settings_section(Section::Skills, w, cx);
            d.start_definition(true, w, cx);
            let draft = d.settings_page.draft.as_ref().unwrap();
            draft.name.update(cx, |s, cx| s.set_value("sample", w, cx));
            draft
                .body
                .update(cx, |s, cx| s.set_value("Test content", w, cx));
        })
    });
    cx.simulate_resize(size(px(640.), px(490.)));
    cx.run_until_parked();
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.settings_back(w, cx);
            assert!(d.settings_page.discard);
            d.save_definition(w, cx);
            assert_eq!(d.settings_page.item().unwrap().content, "Test content");
        })
    });
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    view.read_with(cx, |d, cx| {
        assert!(!d.settings_page.open);
        assert_eq!(
            d.tabs[&d.focused].input.read(cx).value().as_ref(),
            "keep me"
        );
    });
}

#[gpui::test]
fn settings_server_fields_validate_without_opening_a_transport(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    let options = ChatOptions {
        workspace: dir.path().to_owned(),
        ..Default::default()
    };
    let start = Startup::load(home, options, None, store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.run_until_parked();
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-,"
    } else {
        "ctrl-,"
    });
    cx.run_until_parked();
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            assert!(d.settings_page.open);
            d.settings_section(Section::Servers, w, cx);
            d.start_definition(true, w, cx);
            let draft = d.settings_page.draft.as_ref().unwrap();
            draft.name.update(cx, |s, cx| s.set_value("test", w, cx));
            draft
                .server
                .as_ref()
                .unwrap()
                .url
                .update(cx, |s, cx| s.set_value("http://not-local.example", w, cx));
            d.save_definition(w, cx);
            assert!(d.settings_page.error.is_some());
            assert!(!dir.path().join("mcp.json").exists());
            let draft = d.settings_page.draft.as_ref().unwrap();
            draft
                .server
                .as_ref()
                .unwrap()
                .url
                .update(cx, |s, cx| s.set_value("https://example.org/mcp", w, cx));
        })
    });
    cx.run_until_parked();
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.save_definition(w, cx);
            let server = d.settings_page.item().unwrap();
            assert_eq!(server.enabled, Some(false));
            assert_eq!(server.summary, "https://example.org/mcp");
            d.update_preferences(
                |p| {
                    p.grids.insert("MCP servers".into());
                },
                cx,
            );
            d.settings_section(Section::Tools, w, cx);
            d.settings_section(Section::Servers, w, cx);
            assert!(d.settings_page.grid());
            d.start_definition(false, w, cx);
            let draft = d.settings_page.draft.as_mut().unwrap();
            let form = draft.server.as_mut().unwrap();
            form.remote = false;
            form.command.update(cx, |s, cx| {
                s.set_value(
                    std::env::current_exe().unwrap().display().to_string(),
                    w,
                    cx,
                )
            });
            d.save_definition(w, cx);
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(dir.path().join("mcp.json")).unwrap()).unwrap();
            assert!(saved["test"]["command"].is_string());
            assert!(saved["test"]["url"].is_null());
            assert_eq!(saved["test"]["allowed_tools"], serde_json::json!([]));
            assert_eq!(saved["test"]["disabled"], true);
        })
    });
    cx.run_until_parked();
}
