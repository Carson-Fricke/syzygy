use super::*;
use runtime::engine::configuration::PermissionMode;

fn click(cx: &mut gpui::VisualTestContext, id: &'static str) {
    let rect = cx
        .debug_bounds(id)
        .unwrap_or_else(|| panic!("missing {id}"));
    cx.simulate_click(rect.center(), Modifiers::default());
    cx.run_until_parked();
}

#[gpui::test]
fn settings_preview_cancel_apply_and_reset(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    let opts = ChatOptions {
        workspace: dir.path().to_path_buf(),
        ..Default::default()
    };
    let mut start = Startup::load(home, opts, None, store).unwrap();
    let original = syzygy_coding_agent::coding("claude-opus-5-6".into(), None);
    start.chats[start.active].config = Some(original.clone());
    start.chats[start.active].chosen = true;
    let (view, cx) = mount_desktop(cx, start);
    cx.run_until_parked();
    let read = |cx: &mut gpui::VisualTestContext| {
        cx.update(|_, cx| {
            let d = view.read(cx);
            (d.chats[d.active].shown(), d.preview(d.focused).0)
        })
    };
    click(cx, "agent-selector-1");
    let panel = cx.debug_bounds("chat-settings").unwrap();
    let composer = cx.debug_bounds("composer-1").unwrap();
    assert!(
        panel.bottom() <= composer.top() && panel.top() > px(40.),
        "{panel:?} {composer:?}"
    );
    assert_eq!(panel.size.width, px(464.));
    click(cx, "panel-permissions");
    click(cx, "setting-choice-0");
    let (saved, preview) = read(cx);
    assert_eq!(saved, original);
    assert_eq!(
        preview.values().unwrap().permissions,
        PermissionMode::ReadOnly
    );
    click(cx, "panel-compaction");
    click(cx, "setting-choice-2");
    assert_eq!(read(cx).1.values().unwrap().compaction, Some(0.6));
    click(cx, "panel-cancel");
    assert_eq!(read(cx).0, original);
    assert!(cx.update(|_, cx| view.read(cx).panel.is_none()));
    click(cx, "agent-selector-1");
    click(cx, "panel-tools");
    cx.simulate_input("search web");
    cx.run_until_parked();
    assert!(cx.debug_bounds("tool-choice-0").is_some());
    click(cx, "tool-choice-0");
    let expected = read(cx).1;
    assert_ne!(expected.application_tools(), original.application_tools());
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    click(cx, "panel-compaction");
    click(cx, "setting-choice-1");
    click(cx, "panel-apply");
    let (saved, _) = read(cx);
    assert_eq!(saved.application_tools(), expected.application_tools());
    assert_eq!(saved.values().unwrap().compaction, Some(0.8));
    click(cx, "agent-selector-1");
    click(cx, "panel-reset");
    assert_eq!(read(cx).1, original);
    click(cx, "panel-apply");
    assert_eq!(read(cx).0, original);
}

#[gpui::test]
fn selector_search_previews_provider_and_agent_defaults(cx: &mut gpui::TestAppContext) {
    use crate::catalog::Agents;
    use syzygy_app_definitions::agents::Agent;
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let agent = Agent::plain("claude", "claude-opus-5-6");
    let alt = Agent::plain("chatgpt", "gpt-6");
    let mut agents = Agents::default();
    agents.put(None, "reviewer", alt, &agent).unwrap();
    agents.save(&home.catalog).unwrap();
    let store = support::chats_with(&home);
    let options = ChatOptions {
        workspace: dir.path().to_path_buf(),
        ..Default::default()
    };
    let start = Startup::load(home, options, None, store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    // Keep discovery offline, then deliver a catalog after opening the list.
    cx.update(|_, cx| {
        view.update(cx, |d, _| {
            d.lists
                .extend(providers::names().map(|p| (p, Listing::Loading)));
        })
    });
    cx.run_until_parked();
    click(cx, "agent-selector-1");
    click(cx, "panel-model");
    cx.update(|_, cx| {
        view.update(cx, |d, cx| {
            let models = ["gpt-6", "gpt-5.4"]
                .map(runtime::responses::catalog::model)
                .to_vec();
            d.lists.clear();
            d.lists.insert("chatgpt", Listing::Ready(models));
            cx.notify();
        })
    });
    cx.run_until_parked();
    cx.simulate_input("gpt-5.4");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let preview = |cx: &mut gpui::VisualTestContext| {
        cx.update(|_, cx| {
            let d = view.read(cx);
            let (draft, served) = d.preview(d.focused);
            (draft, served.unwrap().id.clone())
        })
    };
    assert_eq!(preview(cx).1, "gpt-5.4");
    click(cx, "panel-harness");
    click(cx, "setting-choice-1");
    assert_ne!(
        preview(cx).0.values().unwrap().harness,
        runtime::engine::configuration::HarnessPick::ModelDefault
    );
    click(cx, "panel-agent");
    click(cx, "agent-choice-1");
    let (draft, id) = preview(cx);
    assert_eq!(crate::label(&draft), "reviewer");
    assert_eq!(id, "gpt-6");
    assert_eq!(
        draft,
        agents.agents["reviewer"]
            .definition(Some("reviewer"))
            .unwrap()
    );
    click(cx, "reasoning-0");
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-enter"
    } else {
        "ctrl-enter"
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let d = view.read(cx);
        assert!(d.panel.is_none());
        assert_eq!(crate::label(&d.chats[d.active].shown()), "reviewer");
    });
}

#[gpui::test]
fn favorite_models_move_to_the_top_and_persist(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    let options = ChatOptions {
        workspace: dir.path().to_path_buf(),
        ..Default::default()
    };
    let start = Startup::load(home, options, None, store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.run_until_parked();
    // Keep discovery offline while the list opens, then deliver the models.
    let open_list = |cx: &mut gpui::VisualTestContext| {
        cx.update(|_, cx| {
            view.update(cx, |d, _| {
                d.lists = providers::names().map(|p| (p, Listing::Loading)).collect();
            })
        });
        click(cx, "panel-model");
        cx.update(|_, cx| {
            view.update(cx, |d, cx| {
                let models = ["gpt-6", "gpt-5.4"].map(runtime::responses::catalog::model);
                let claude = runtime::anthropic::catalog::model("claude-opus-5-6");
                d.lists = [
                    ("chatgpt", Listing::Ready(models.to_vec())),
                    ("claude", Listing::Ready(vec![claude])),
                ]
                .into();
                cx.notify();
            })
        });
        cx.run_until_parked();
    };
    let preview = |cx: &mut gpui::VisualTestContext| {
        cx.update(|_, cx| {
            let d = view.read(cx);
            d.preview(d.focused).0.model().clone()
        })
    };
    let saved = |cx: &mut gpui::VisualTestContext| {
        view.read_with(cx, |d, _| d.home.preferences().unwrap().favorite_models)
    };
    let hover = |cx: &mut gpui::VisualTestContext, id: &'static str| {
        let row = cx.debug_bounds(id).unwrap();
        cx.simulate_mouse_move(row.center(), None, Modifiers::default());
        cx.run_until_parked();
    };

    click(cx, "agent-selector-1");
    open_list(cx);
    // The last row is the Claude model. Its star appears with the pointer.
    let before = preview(cx);
    assert!(cx.debug_bounds("favorite-2").is_none());
    hover(cx, "model-2");
    assert!(cx.debug_bounds("favorite-1").is_none());
    let provider_row = cx.debug_bounds("model-2").unwrap();
    click(cx, "favorite-2");
    assert_eq!(
        serde_json::json!(saved(cx)),
        serde_json::json!({"claude": ["claude-opus-5-6"]})
    );
    // Starring a model doesn't choose it.
    assert_eq!(preview(cx), before);
    assert!(cx.debug_bounds("model-0").unwrap().bottom() < provider_row.top());

    // It is now first, for the pointer and for Enter.
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(preview(cx), "claude-opus-5-6");

    // Search still applies to favorites.
    open_list(cx);
    cx.simulate_input("gpt-5.4");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(preview(cx), "gpt-5.4");

    // A favorite saved by another window shows up when the list opens again.
    view.read_with(cx, |d, _| {
        d.home
            .change_preferences(|p| p.set_favorite("chatgpt", "gpt-6", true))
            .unwrap()
    });
    open_list(cx);
    hover(cx, "model-0");
    click(cx, "favorite-0");
    assert_eq!(
        serde_json::json!(saved(cx)),
        serde_json::json!({"claude": ["claude-opus-5-6"]})
    );
    assert_eq!(preview(cx), "gpt-5.4");
}

#[test]
fn removing_the_last_favorite_drops_its_provider() {
    let mut prefs = crate::catalog::preferences::Preferences::default();
    prefs.set_favorite("claude", "a", true);
    prefs.set_favorite("claude", "a", true);
    prefs.set_favorite("claude", "b", true);
    prefs.set_favorite("claude", "a", false);
    assert!(prefs.is_favorite("claude", "b") && !prefs.is_favorite("claude", "a"));
    prefs.set_favorite("claude", "b", false);
    prefs.set_favorite("chatgpt", "missing", false);
    assert!(prefs.favorite_models.is_empty());
}

#[gpui::test]
fn factory_pick_on_a_new_chat_survives_clicking_back_into_the_composer(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    std::fs::write(
        &home.catalog,
        r#"{"agents":{"primary":{"provider":"chatgpt","model":"gpt-6.3-astra"}}}"#,
    )
    .unwrap();
    let store = support::chats_with(&home);
    let options = ChatOptions {
        workspace: dir.path().into(),
        ..Default::default()
    };
    let start = Startup::load(home, options, None, store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.run_until_parked();
    click(cx, "agent-selector-1");
    click(cx, "panel-agent");
    click(cx, "agent-choice-1");
    click(cx, "composer-1");
    cx.update(|_, cx| {
        let d = view.read(cx);
        assert!(d.panel.is_none());
        let chosen = d.chats[d.active].shown();
        assert_eq!(crate::label(&chosen), "software-factory");
        assert_eq!(chosen.application_tools(), ["launch_workflow"]);
        assert_eq!(chosen.values().unwrap().reasoning, "xhigh");
    });
}

#[gpui::test]
fn active_chat_applies_permissions_to_its_own_waiting_approval(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    store.create("chat", &support::binding(dir.path())).unwrap();
    let start = Startup::load(home, ChatOptions::default(), Some("chat".into()), store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.run_until_parked();
    let pending = |owner: &str| {
        let (answer, reply) = std::sync::mpsc::channel();
        (
            worker::PendingApproval {
                id: Uuid::new_v4(),
                owner: owner.into(),
                kind: syzygy_local_tools::approve::ActionKind::Command,
                preview: "test".into(),
                answer,
            },
            reply,
        )
    };
    let (root, answer) = pending("chat");
    let (child, child_answer) = pending("delegate");
    cx.update(|_, cx| {
        view.update(cx, |d, cx| {
            let chat = &mut d.chats[d.active];
            chat.busy = true;
            chat.can_configure = false;
            chat.approvals.extend([root, child]);
            cx.notify();
        })
    });
    cx.run_until_parked();
    click(cx, "agent-selector-1");
    click(cx, "panel-permissions");
    click(cx, "setting-choice-3");
    assert!(answer.try_recv().is_err());
    click(cx, "panel-apply");
    assert_eq!(answer.try_recv(), Ok(true));
    assert_eq!(
        child_answer.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    );
    cx.update(|_, cx| {
        assert_eq!(
            view.read(cx)
                .store
                .settings("chat")
                .unwrap()
                .facts
                .permissions,
            PermissionMode::Autonomous
        )
    });
}

#[gpui::test]
fn wheel_only_queries_the_selected_account_and_skips_forks(cx: &mut gpui::TestAppContext) {
    use runtime::engine::Lifecycle;
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    let primary = support::binding(dir.path());
    store.create("chat", &primary).unwrap();
    let mut start =
        Startup::load(home, ChatOptions::default(), Some("chat".into()), store).unwrap();
    let root = start.active;
    for (name, fork_at) in [("Reviewer", None), ("Sibling", Some(1))] {
        let mut session = support::binding(dir.path());
        session.account.fingerprint = name.into();
        start.store.create(name, &session).unwrap();
        let mut child = Chat {
            id: name.into(),
            title: name.into(),
            parent: Some(root),
            agent: fork_at.is_none(),
            agent_status: Some(Lifecycle::Running),
            busy: true,
            fork_at,
            ..Chat::default()
        };
        let projection = &mut child.transcript.usage.requests;
        projection.refresh(start.store.engine(), name).unwrap();
        assert_eq!(projection.active().unwrap().account(), session.account);
        let index = start.chats.len();
        start.chats[root].children.push(index);
        start.chats.push(child);
    }
    let (view, cx) = mount_desktop(cx, start);
    cx.run_until_parked();
    click(cx, "context-meter-1");
    assert!(cx.debug_bounds("usage-account-2").is_none());
    view.read_with(cx, |d, _| {
        assert_eq!(d.account_reports.len(), 1);
        assert!(d.account_reports.contains_key(&primary.account));
    });
    click(cx, "usage-account-1");
    view.read_with(cx, |d, _| {
        assert_eq!(d.account_reports.len(), 2);
        assert!(
            d.account_reports
                .keys()
                .any(|a| a.fingerprint == "Reviewer")
        );
    });
}

#[gpui::test]
fn agent_wheel_inspects_accounts_without_exposing_settings(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    store.create("chat", &support::binding(dir.path())).unwrap();
    let start = Startup::load(home, ChatOptions::default(), Some("chat".into()), store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.update(|_, cx| {
        view.update(cx, |d, cx| {
            d.chats[d.active].agent = true;
            cx.notify();
        })
    });
    cx.run_until_parked();
    click(cx, "context-meter-1");
    assert!(cx.debug_bounds("usage-account-0").is_some());
    assert!(cx.debug_bounds("panel-done").is_none());
    click(cx, "usage-context");
    assert!(cx.debug_bounds("panel-window").is_none());
    assert!(cx.debug_bounds("panel-compaction").is_none());
    click(cx, "usage-providers");
    click(cx, "usage-account-0");
    assert!(cx.debug_bounds("provider-usage").is_some());
}

#[gpui::test]
fn saved_chat_settings_keep_controls_on_screen_and_commit_together(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    store.create("chat", &support::binding(dir.path())).unwrap();
    let start = Startup::load(home, ChatOptions::default(), Some("chat".into()), store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.simulate_resize(size(px(396.), px(540.)));
    cx.run_until_parked();
    click(cx, "context-meter-1");
    assert!(cx.debug_bounds("provider-usage").is_some());
    click(cx, "usage-context");
    assert!(cx.debug_bounds("panel-window").is_some());
    click(cx, "usage-providers");
    assert!(cx.debug_bounds("provider-usage").is_some());
    click(cx, "panel-done");
    let panel = cx.debug_bounds("chat-settings").unwrap();
    let apply = cx.debug_bounds("panel-apply").unwrap();
    assert!(
        panel.left() >= px(0.) && panel.right() <= px(396.) && panel.top() >= px(40.),
        "{panel:?}"
    );
    assert!(panel.contains(&apply.center()), "{panel:?} {apply:?}");
    cx.simulate_resize(size(px(1300.), px(940.)));
    cx.run_until_parked();
    click(cx, "panel-permissions");
    click(cx, "setting-choice-0");
    click(cx, "panel-compaction");
    click(cx, "setting-choice-1");
    let saved = |cx: &mut gpui::VisualTestContext| {
        cx.update(|_, cx| {
            view.read(cx)
                .store
                .settings("chat")
                .unwrap()
                .config
                .values()
                .unwrap()
        })
    };
    assert_eq!(saved(cx).permissions, PermissionMode::Ask);
    click(cx, "panel-apply");
    let values = saved(cx);
    assert_eq!(values.permissions, PermissionMode::ReadOnly);
    assert_eq!(values.compaction, Some(0.8));
}
