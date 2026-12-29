use super::*;
use runtime::engine::Launch;
use serde_json::json;

#[gpui::test]
fn workflow_agent_links_open_the_chat_and_preserve_the_run(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let agent = json!({"provider":"claude","model":"claude-scripted","delegation_budget":0});
    std::fs::write(
        &home.catalog,
        json!({"agents":{"primary":agent,"planner":agent}}).to_string(),
    )
    .unwrap();
    let spec = json!({"plan":{"initial":"scope","version":"1","phases":[
        {"name":"scope","agent":"planner","assignment":"Scope this change","routes":{"pass":["a","b"]}},
        {"name":"a","routes":{"ok":["done.a"]}},
        {"name":"b","routes":{"ok":["done.b"]}},
        {"name":"done","inputs":["a","b"],"outcome":"completed"}
    ]}});
    std::fs::write(home.directory.join("workflows.json"), spec.to_string()).unwrap();
    let store = support::chats_with(&home);
    store.create("chat", &support::binding(dir.path())).unwrap();
    let engine = store.engine();
    let run = engine
        .launch("chat", Launch::new("plan", json!({})))
        .unwrap()
        .id;
    engine.turn(&run).unwrap();
    let graph = engine.workflow_graph(&run, None).unwrap();
    let agent = &graph.agents[0];
    let start = Startup::load(home, ChatOptions::default(), Some("chat".into()), store).unwrap();
    let run_index = start.chats.iter().position(|c| c.id == run).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    let show_run = |cx: &mut gpui::VisualTestContext| {
        cx.update(|w, cx| view.update(cx, |d, cx| d.select(run_index, w, cx)));
        cx.run_until_parked();
    };
    let click = |cx: &mut gpui::VisualTestContext, selector, shift| {
        let at = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("Missing {selector}"))
            .center();
        cx.simulate_click(
            at,
            Modifiers {
                shift,
                ..Default::default()
            },
        );
        cx.run_until_parked();
    };
    show_run(cx);
    assert!(cx.debug_bounds("workflow-overview").is_some());
    assert!(cx.debug_bounds("workflow-count-Running-1").is_some());
    assert!(cx.debug_bounds("workflow-count-Pending-3").is_some());
    click(cx, "graph-control-5", false);
    click(cx, "workflow-history-2", false);
    assert!(cx.debug_bounds("workflow-snapshot-2").is_some());
    click(cx, "workflow-live", false);
    // Both junctions are inspectable. The join points at its receiving
    // phase and the fork uses the existing route inspector.
    click(cx, "graph-join-done", false);
    assert!(cx.debug_bounds("selected-phase").is_some());
    click(cx, "graph-split-scope-pass", false);
    assert!(cx.debug_bounds("inspecting-route-scope-pass").is_some());
    click(cx, "graph-node-2-scope", false);
    click(cx, "graph-control-3", false);
    // The graph may arrive before the background sidebar discovery.
    cx.update(|_, cx| {
        view.update(cx, |d, _| {
            assert_eq!(d.chats.pop().unwrap().id, agent.id);
            d.chats[run_index].children.clear();
        })
    });
    click(cx, "graph-agent-scope-0", false);
    let chat_tab = cx.update(|_, cx| {
        let d = view.read(cx);
        let chat = &d.chats[d.active];
        assert_eq!(chat.id, agent.id);
        assert!(chat.agent && d.tabs[&d.focused].page.phase.is_none());
        assert!(
            chat.transcript.turns[0]
                .prompt
                .contains("Scope this change")
        );
        d.focused
    });
    show_run(cx);
    click(cx, "workflow-chat-planner ↗", false);
    assert_eq!(cx.update(|_, cx| view.read(cx).focused), chat_tab);
    show_run(cx);
    click(cx, "graph-agent-scope-0", true);
    cx.update(|_, cx| {
        let d = view.read(cx);
        assert_eq!(d.chats[d.active].id, agent.id);
        assert_ne!(d.focused, chat_tab);
        assert!(d.showing(run_index));
        assert_eq!(d.layout.visible().len(), 2);
    });
}

#[gpui::test]
fn workflow_retries_open_distinct_turns_of_a_reused_agent(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let agent = json!({"provider":"claude","model":"claude-scripted","delegation_budget":0});
    std::fs::write(
        &home.catalog,
        json!({"agents":{"primary":agent,"editor":agent}}).to_string(),
    )
    .unwrap();
    let spec = json!({"revise":{"initial":"draft","version":"1","phases":[
        {"name":"draft","agent":"editor","reuse":true,"assignment":"Write a note","routes":{"again":["draft"],"ok":["done"]}},
        {"name":"done","outcome":"completed"}
    ]}});
    std::fs::write(home.directory.join("workflows.json"), spec.to_string()).unwrap();
    let store = support::chats_with(&home);
    store.create("chat", &support::binding(dir.path())).unwrap();
    let engine = store.engine();
    let run = engine
        .launch("chat", Launch::new("revise", json!({})))
        .unwrap()
        .id;
    engine.turn(&run).unwrap();
    let first = engine.workflow_graph(&run, None).unwrap();
    let editor = &first.agents[0].id;
    engine
        .complete_phase(
            editor,
            &json!({"route":"again","report":"First pass\n\n".repeat(60)}),
            None,
            None,
        )
        .unwrap()
        .unwrap();
    let ready = engine.workflow_graph(&run, None).unwrap();
    let state = workflow::phase_status(&ready, "draft");
    assert_eq!(state.text, "Ready");
    assert_eq!(state.number, Some(2));
    engine.turn(&run).unwrap();
    let second = engine.workflow_graph(&run, None).unwrap();
    assert_eq!(second.agents[1].id, *editor);
    let mut start =
        Startup::load(home, ChatOptions::default(), Some("chat".into()), store).unwrap();
    let index = start.chats.iter().position(|c| c.id == run).unwrap();
    let agent = start.chats.iter().position(|c| &c.id == editor).unwrap();
    let parent = start.chats[index].parent.unwrap();
    start.chats[parent].expanded = true;
    start.chats[index].expanded = true;
    let (view, cx) = mount_desktop(cx, start);
    cx.run_until_parked();
    let click = |cx: &mut gpui::VisualTestContext, name: &'static str| {
        let at = cx
            .debug_bounds(name)
            .unwrap_or_else(|| panic!("Missing {name}"))
            .center();
        cx.simulate_click(at, Modifiers::default());
        cx.run_until_parked();
    };
    assert_eq!(index, 1);
    click(cx, "sidebar-phase-1-draft");
    assert!(cx.debug_bounds("selected-phase").is_some());
    assert!(cx.debug_bounds("workflow-retry-1").is_some());
    for n in [1, 2, 1] {
        let (name, visible, hidden) = if n == 1 {
            ("sidebar-attempt-1-draft-1", "prompt-3-0", "prompt-3-1")
        } else {
            ("sidebar-attempt-1-draft-2", "prompt-4-1", "prompt-4-0")
        };
        click(cx, name);
        let tab = cx.update(|_, cx| {
            let d = view.read(cx);
            let tab = d.focused;
            assert_eq!(d.tabs[&tab].page.phase.as_ref().unwrap().attempt, Some(n));
            assert_eq!(d.phase_agent(tab), Some(agent));
            assert_eq!(
                d.destination(tab),
                (n == 2).then_some(Destination::Agent(agent, 2))
            );
            assert_eq!(d.tabs[&tab].turns.item_count(), 1);
            tab
        });
        assert_eq!(tab as u64, n + 2);
        assert!(cx.debug_bounds(visible).is_some());
        assert!(cx.debug_bounds(hidden).is_none());
    }
    assert!(cx.debug_bounds("readonly-composer-3").is_some());
    assert!(cx.debug_bounds("composer-4").is_some());
    assert!(cx.debug_bounds("turn-mark-4-0").is_some());
    assert!(cx.debug_bounds("turn-mark-4-1").is_none());

    // A long phase report scrolls above the transcript, even in a short pane.
    click(cx, "toggle-details-3");
    let details = cx.debug_bounds("phase-details-3").unwrap();
    let pane = cx.debug_bounds("view-3").unwrap();
    assert!(details.size.height > px(0.));
    assert!(details.bottom() <= pane.top() + pane.size.height * 0.32 + px(1.));
    assert!(cx.debug_bounds("prompt-3-0").unwrap().top() >= details.bottom());

    // An already running owner needs no new provider. Only the current
    // assignment receives input, through the normal desktop send action.
    click(cx, "sidebar-attempt-1-draft-2");
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.chats[parent].busy = true;
            d.set_input("Please revise the note".into(), w, cx);
            d.send(d.focused, w, cx);
        })
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let d = view.read(cx);
        assert!(d.tabs[&d.focused].input.read(cx).value().is_empty());
        let turns = &d.chats[agent].transcript.turns;
        assert_eq!(turns[2].prompt, "Please revise the note");
        assert!(turns[2].operator);
        assert_eq!(d.chat_view(3).turns, 0..1);
        assert_eq!(d.chat_view(4).turns, 1..3);
    });

    // Simulate a rebind after a draft was typed but before the UI learned
    // of the new term. The engine must reject the stale delivery atomically.
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.set_input("Keep this draft".into(), w, cx);
            let engine = d.store.engine();
            engine
                .complete_phase(
                    editor,
                    &json!({"route":"again","report":"Second pass"}),
                    None,
                    None,
                )
                .unwrap()
                .unwrap();
            engine.turn(&run).unwrap();
            assert_eq!(engine.conversation(editor).unwrap().term, 3);
            d.send(d.focused, w, cx);
            assert!(d.chats[agent].error.is_some());
            d.request_refresh(index, false, cx);
        })
    });
    cx.run_until_parked();
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            assert!(d.destination(d.focused).is_none());
            assert_eq!(
                d.tabs[&d.focused].input.read(cx).value().as_ref(),
                "Keep this draft"
            );
            assert!(
                d.chats[agent]
                    .transcript
                    .turns
                    .iter()
                    .all(|t| t.prompt != "Keep this draft")
            );
            let engine = d.store.engine();
            engine
                .complete_phase(
                    editor,
                    &json!({"route":"ok","report":"Finished"}),
                    None,
                    None,
                )
                .unwrap()
                .unwrap();
            engine.turn(&run).unwrap();
            d.select(agent, w, cx);
        })
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let d = view.read(cx);
        assert!(
            d.destination(d.focused).is_none(),
            "closed agent must not target the parent"
        );
        assert_eq!(d.active, agent);
    });
    assert!(cx.debug_bounds("readonly-composer-5").is_some());
}
