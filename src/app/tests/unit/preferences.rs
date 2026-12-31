use super::{definition::template, *};
use crate::{
    ChatOptions,
    desktop::{Startup, workspace_tests::mount_desktop},
    support,
};
use core::prelude::v1::test;
use std::fs;
use syzygy_app_definitions::agents;
use tempfile::tempdir;

#[gpui::test]
fn enabling_a_message_hook_requires_review_and_a_failure_keeps_the_draft(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    let options = ChatOptions {
        workspace: dir.path().to_owned(),
        ..Default::default()
    };
    let start = Startup::load(home, options, None, store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.open_settings(&OpenSettings, w, cx);
            d.settings_section(Section::Hooks, w, cx);
            d.start_definition(true, w, cx);
            let draft = d.settings_page.draft.as_ref().unwrap();
            assert_eq!(draft.hook, Some(HookEvent::UserInput));
            draft.name.update(cx, |s, cx| s.set_value("review", w, cx));
            let argv = serde_json::json!([dir.path().join("missing-hook.exe")]);
            draft
                .body
                .update(cx, |s, cx| s.set_value(argv.to_string(), w, cx));
            d.save_definition(w, cx);
            let item = d.settings_page.item().unwrap().clone();
            assert_eq!(item.enabled, Some(false));
            d.confirm_hook(item, w, cx);
        })
    });
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Enable hook");
    cx.run_until_parked();
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            assert_eq!(d.settings_page.item().unwrap().enabled, Some(true));
            d.settings_back(w, cx);
            d.set_input("Draft stays here".into(), w, cx);
            d.send(d.focused, w, cx);
        })
    });
    cx.run_until_parked();
    view.read_with(cx, |d, cx| {
        let chat = &d.chats[d.active];
        assert!(
            chat.error.as_deref().is_some_and(|e| e.contains("review")),
            "{:?}",
            chat.error
        );
        assert!(!chat.busy && chat.submitted.is_none() && chat.transcript.turns.is_empty());
        assert_eq!(
            d.tabs[&d.focused].input.read(cx).value().as_ref(),
            "Draft stays here"
        );
    });
}

#[test]
fn provider_activity_counts_recorded_requests_by_account_and_model() {
    use runtime::contracts::model::TokenUsage;
    use std::sync::Arc;
    let dir = tempdir().unwrap();
    let store = support::chats_with(&support::home(dir.path()));
    let binding = support::binding(dir.path());
    let script = Arc::new(support::Script::default());
    for chat in ["first", "second"] {
        store.create(chat, &binding).unwrap();
        let mut reply = support::reply(chat, "Done", &[]);
        reply.usage = Some(Box::new(TokenUsage {
            input_tokens: Some(200),
            cached_input_tokens: Some(80),
            output_tokens: Some(13),
            cost_usd_nanos: (chat == "first").then_some(200_000),
            ..Default::default()
        }));
        script.then(vec![support::Step::Complete(reply)]);
        let run = support::run(&binding, &script, &Arc::default(), false);
        store
            .drive(chat, run, Some(crate::chats::Prompt::new("p", "Hello")))
            .unwrap();
    }
    let activity = store.account_activity(&binding.account).unwrap();
    assert_eq!(activity.total.requests, 2);
    assert_eq!(activity.total.input.value, 400);
    assert_eq!(activity.total.cached.value, 160);
    assert_eq!(activity.total.total.value, 426);
    assert_eq!(activity.total.cost_usd_nanos.reports, 1);
    assert_eq!(activity.models["claude-scripted"], activity.total);
    let mut other = binding.account.clone();
    other.fingerprint = "another-key".into();
    assert!(store.account_activity(&other).unwrap().models.is_empty());
}

#[gpui::test]
fn selecting_provider_loads_usage_and_models_even_if_discovery_fails(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempdir().unwrap();
    let mut home = support::home(dir.path());
    // Supply a test binding but no saved ChatGPT login. Discovery fails
    // locally and never sends credentials or a model request.
    home.transports.insert(
        "chatgpt".into(),
        std::sync::Arc::new(support::Script::serving("gpt-test")),
    );
    let store = support::chats_with(&home);
    let options = ChatOptions {
        workspace: dir.path().to_owned(),
        ..Default::default()
    };
    let start = Startup::load(home, options, None, store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.open_settings(&OpenSettings, w, cx);
            d.settings_section(Section::Providers, w, cx);
        })
    });
    cx.run_until_parked();
    let provider = cx.debug_bounds("provider-chatgpt").unwrap();
    cx.simulate_click(provider.center(), Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |d, _| {
        assert_eq!(d.settings_page.provider, Some("chatgpt"));
        assert!(d.settings_page.details.is_some());
        assert!(matches!(d.lists.get("chatgpt"), Some(Listing::Failed(_))));
        assert!(
            d.account_reports
                .contains_key(&d.home.account("chatgpt").unwrap())
        );
    });
    assert!(cx.debug_bounds("settings-activity").is_some());
    assert!(cx.debug_bounds("settings-models").is_some());
    // Models arriving while this page is open should appear immediately.
    cx.update(|_, cx| {
        view.update(cx, |d, cx| {
            let model = runtime::responses::catalog::model("gpt-test");
            d.lists.insert("chatgpt", Listing::Ready(vec![model]));
            cx.notify();
        })
    });
    cx.simulate_resize(size(px(640.), px(680.)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("settings-model-gpt-test").is_some());
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    view.read_with(cx, |d, _| assert!(d.settings_page.details.is_none()));
}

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
    let tools = home.items(Section::Tools).unwrap();
    for item in &tools {
        assert!(
            item.content.contains(' ')
                && item.content != item.title
                && !item.content.contains("Grant ID")
        );
    }
    let command = tools.into_iter().find(|i| i.key == "shell").unwrap();
    assert!(command.content.contains("MCP servers"));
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
    let presets = cx.debug_bounds("pane-presets").unwrap();
    let search = cx.debug_bounds("header-search").unwrap();
    let back = cx.debug_bounds("header-back").unwrap();
    assert!(open.right() <= back.left() && back.right() <= search.left());
    assert!(open.bottom() < presets.top());
    assert_eq!(
        presets.center().y,
        cx.debug_bounds("tab-1").unwrap().center().y
    );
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
    let drag = cx.debug_bounds("header-drag").unwrap();
    assert!(
        drag.size.width > px(80.) && drag.size.height > px(20.),
        "{drag:?}"
    );
    assert!(cx.debug_bounds("settings-reload").unwrap().top() >= drag.bottom());
    // Click the original positions to verify the same controls are live in Settings.
    cx.simulate_click(search.center(), Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |d, _| assert!(d.searching && d.settings_page.open));
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    view.read_with(cx, |d, _| assert!(!d.searching && d.settings_page.open));
    cx.simulate_click(back.center(), Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |d, _| assert!(!d.settings_page.open));
    cx.simulate_click(open.center(), Modifiers::default());
    cx.run_until_parked();
    for section in Section::ALL {
        let pos = cx.debug_bounds(section.title()).unwrap();
        cx.simulate_click(pos.center(), Modifiers::default());
        cx.run_until_parked();
        if section == Section::Tools {
            assert!(cx.debug_bounds("tool-description").is_some());
        }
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
            draft.body.update(cx, |s, cx| {
                s.set_value("# Test\n\n**Bold** and `code`", w, cx)
            });
        })
    });
    cx.simulate_resize(size(px(640.), px(490.)));
    cx.run_until_parked();
    cx.simulate_click(open.center(), Modifiers::default());
    cx.run_until_parked();
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            assert!(d.settings_page.open);
            assert!(matches!(d.settings_page.discard, Some(Exit::Tabs)));
            d.save_definition(w, cx);
            assert_eq!(
                d.settings_page.item().unwrap().content,
                "# Test\n\n**Bold** and `code`"
            );
        })
    });
    cx.simulate_resize(size(px(1140.), px(780.)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("skill-markdown").unwrap().size.width > px(100.));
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
fn shared_header_keeps_sidebar_state_and_confirms_before_leaving_an_edit(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    store
        .create("saved-chat", &support::binding(dir.path()))
        .unwrap();
    let options = ChatOptions {
        workspace: dir.path().to_owned(),
        ..Default::default()
    };
    let start = Startup::load(home, options, None, store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.run_until_parked();
    let gear = cx.debug_bounds("open-settings").unwrap().center();
    let sidebar = cx.debug_bounds("toggle-sidebar").unwrap().center();
    let search = cx.debug_bounds("header-search").unwrap().center();
    cx.simulate_click(gear, Modifiers::default());
    cx.run_until_parked();
    cx.simulate_click(sidebar, Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |d, _| {
        assert!(d.settings_page.nav_hidden);
        assert_eq!(d.sidebar_width, None);
    });
    cx.simulate_click(sidebar, Modifiers::default());
    cx.run_until_parked();
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            assert!(!d.settings_page.nav_hidden);
            d.settings_section(Section::Skills, w, cx);
            d.start_definition(true, w, cx);
            let draft = d.settings_page.draft.as_ref().unwrap();
            draft.name.update(cx, |s, cx| s.set_value("pending", w, cx));
        })
    });
    cx.run_until_parked();
    cx.simulate_click(search, Modifiers::default());
    cx.run_until_parked();
    cx.simulate_input("saved-chat");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    view.read_with(cx, |d, _| {
        assert!(d.settings_page.open && d.settings_page.draft.is_some());
        assert!(!d.searching);
        assert_ne!(d.chats[d.active].id, "saved-chat");
    });
    let discard = cx.debug_bounds("settings-discard").unwrap();
    cx.simulate_click(discard.center(), Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |d, _| {
        assert!(!d.settings_page.open);
        assert_eq!(d.chats[d.active].id, "saved-chat");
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
