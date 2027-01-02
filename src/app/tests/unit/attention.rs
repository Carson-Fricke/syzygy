use super::*;

const LAYOUT: &str = "desktop-layout.json";

/// "chat" is open and long enough to scroll. "other" has no tab.
fn long_chat<'a>(
    cx: &'a mut gpui::TestAppContext,
    root: &std::path::Path,
) -> (Entity<Desktop>, &'a mut gpui::VisualTestContext) {
    let home = support::home(root);
    let store = support::chats_with(&home);
    let binding = support::binding(root);
    store.create("chat", &binding).unwrap();
    store.create("other", &binding).unwrap();
    let script = Arc::new(support::Script::default());
    script.reply("r", "A reply.", &[]);
    let run = support::run(&binding, &script, &Arc::default(), false);
    store
        .drive("chat", run, Some(Prompt::new("first", "A prompt")))
        .unwrap();
    let events = store.events("chat", 0).unwrap();
    let options = ChatOptions {
        workspace: root.to_owned(),
        ..Default::default()
    };
    let start = Startup::load(home, options, Some("chat".into()), store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.update(|w, cx| {
        w.activate_window();
        view.update(cx, |d, cx| {
            d.chats[0].transcript = Transcript::default();
            d.chats[0].transcript.inherit(vec![events; 120]);
            cx.notify();
        })
    });
    cx.run_until_parked();
    (view, cx)
}

/// The run in `index` ends, as the operator asked or by itself.
fn finish(
    view: &Entity<Desktop>,
    index: usize,
    stopped: bool,
    cx: &mut gpui::VisualTestContext,
) -> bool {
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.chats[index].busy = true;
            d.chats[index].stopping = stopped;
            d.receive(index, Update::Finished(Ok(Finish::Done)), w, cx);
            cx.notify();
        })
    });
    cx.run_until_parked();
    view.read_with(cx, |d, _| d.chats[index].unread)
}

fn saved_unread(root: &std::path::Path) -> Value {
    let layout = std::fs::read(root.join(LAYOUT)).unwrap();
    serde_json::from_slice::<Value>(&layout).unwrap()["unread"].clone()
}

#[gpui::test]
fn resizing_keeps_the_end_or_the_turn_being_read(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let (view, cx) = long_chat(cx, &dir.path().canonicalize().unwrap());
    let list = view.read_with(cx, |d, _| d.tabs[&1].turns.clone());
    cx.update(|_, cx| {
        view.update(cx, |d, cx| {
            d.chats[0].transcript.turns[119].summary = Some("A reflowing paragraph. ".repeat(60));
            d.jump_to_end(1, cx);
        })
    });
    cx.run_until_parked();
    let wide = list.bounds_for_item(119).unwrap();
    for (width, height) in [(740., 610.), (741., 609.), (1250., 930.), (1250., 575.)] {
        cx.simulate_resize(size(px(width), px(height)));
        cx.run_until_parked();
        let last = list.bounds_for_item(119).unwrap();
        let viewport = list.viewport_bounds();
        assert!(
            (last.bottom() - viewport.bottom()).abs() <= px(1.),
            "{last:?} {viewport:?}"
        );
        if width < 800. {
            assert!(last.size.height > wide.size.height);
            assert_eq!(viewport.size.width, wide.size.width);
        }
        assert!(cx.debug_bounds("turn-tick-1-119").is_some());
    }
    cx.update(|_, cx| view.update(cx, |d, cx| d.jump_to(1, 50, cx)));
    cx.run_until_parked();
    cx.simulate_resize(size(px(740.), px(620.)));
    cx.run_until_parked();
    assert_eq!(list.logical_scroll_top().item_ix, 50);
    assert!(cx.debug_bounds("turn-tick-1-50").is_some());
    // Far outside the overdraw, the last row retains its cached estimate.
    assert!(list.bounds_for_item(119).is_some());
}

#[gpui::test]
fn scrolling_to_the_bottom_selects_the_last_visible_turn(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let (view, cx) = long_chat(cx, &dir.path().canonicalize().unwrap());
    let list = view.read_with(cx, |d, _| d.tabs[&1].turns.clone());
    let first = list.logical_scroll_top().item_ix;
    assert!(first < 119);
    cx.update(|_, cx| view.update(cx, |d, cx| d.jump_to(1, first - 1, cx)));
    cx.run_until_parked();
    let position = cx.debug_bounds("view-1").unwrap().center();
    cx.simulate_event(ScrollWheelEvent {
        position,
        delta: ScrollDelta::Lines(point(0., -50.)),
        ..Default::default()
    });
    cx.run_until_parked();
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(200));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(view.read_with(cx, |d, _| d.tabs[&1].following()));
    assert_eq!(list.logical_scroll_top().item_ix, first);
    let active = cx.debug_bounds("turn-mark-1-119").unwrap();
    let earlier = cx.debug_bounds("turn-mark-1-118").unwrap();
    assert!(active.size.width > earlier.size.width);

    // Dragging the scrollbar doesn't dispatch a wheel event to clear a jump.
    cx.update(|_, cx| view.update(cx, |d, cx| d.jump_to(1, 50, cx)));
    cx.run_until_parked();
    list.set_offset_from_scrollbar(point(px(0.), -list.max_offset_for_scrollbar().height));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(200));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(view.read_with(cx, |d, _| d.tabs[&1].following()));
    assert!(cx.debug_bounds("turn-mark-1-119").unwrap().size.width > earlier.size.width);
}

#[gpui::test]
fn long_prompts_expand_and_collapse_inside_the_bubble(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let (view, cx) = long_chat(cx, &dir.path().canonicalize().unwrap());
    cx.simulate_resize(size(px(1480.), px(1400.)));
    let text = "A long prompt with 🪐 and repeated words. ".repeat(48);
    cx.update(|_, cx| {
        view.update(cx, |d, cx| {
            d.chats[0].transcript.turns[50].prompt = text.clone();
            d.chats[0].transcript.turns[51].prompt = "line\n".repeat(2000);
            d.chats[0].transcript.turns[52].prompt = ["line"; 16].join("\n");
            d.chats[0].transcript.turns[53].prompt = ["line"; 17].join("\n");
            d.jump_to(1, 52, cx);
        })
    });
    cx.run_until_parked();
    let max_height = cx.debug_bounds("prompt-1-52").unwrap().size.height;
    assert!(cx.debug_bounds("toggle-prompt-1-52").is_none());
    assert!(cx.debug_bounds("toggle-prompt-1-53").is_some());
    assert_eq!(
        cx.debug_bounds("prompt-1-53").unwrap().size.height,
        max_height
    );

    cx.update(|_, cx| view.update(cx, |d, cx| d.jump_to(1, 50, cx)));
    cx.run_until_parked();
    let collapsed = cx.debug_bounds("prompt-1-50").unwrap();
    let toggle = cx.debug_bounds("toggle-prompt-1-50").unwrap();
    assert_eq!(collapsed.size.height, max_height);
    assert!(collapsed.contains(&toggle.center()));
    assert_eq!(
        cx.debug_bounds("prompt-1-51").unwrap().size.height,
        max_height
    );
    assert!(cx.debug_bounds("toggle-prompt-1-51").is_some());
    cx.simulate_click(toggle.center(), Modifiers::default());
    cx.run_until_parked();
    let expanded = cx.debug_bounds("prompt-1-50").unwrap();
    assert!(expanded.size.height > collapsed.size.height + px(100.));
    let toggle = cx.debug_bounds("toggle-prompt-1-50").unwrap();
    assert!(expanded.contains(&toggle.center()));
    cx.simulate_click(toggle.center(), Modifiers::default());
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("prompt-1-50").unwrap(), collapsed);
    view.read_with(cx, |d, _| {
        assert_eq!(d.chats[0].transcript.turns[50].prompt, text)
    });

    // Scroll through a large paste and collapse it at the far end.
    let list = view.read_with(cx, |d, _| d.tabs[&1].turns.clone());
    let toggle = cx.debug_bounds("toggle-prompt-1-51").unwrap();
    cx.simulate_click(toggle.center(), Modifiers::default());
    cx.run_until_parked();
    let toggle = cx.debug_bounds("toggle-prompt-1-51").unwrap();
    let offset = toggle.center().y - list.bounds_for_item(51).unwrap().top() - px(100.);
    assert!(offset > list.viewport_bounds().size.height);
    list.scroll_to(ListOffset {
        item_ix: 51,
        offset_in_item: offset,
    });
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let toggle = cx.debug_bounds("toggle-prompt-1-51").unwrap();
    cx.simulate_click(toggle.center(), Modifiers::default());
    cx.run_until_parked();
    assert_eq!(list.logical_scroll_top().item_ix, 51);
    assert_eq!(list.logical_scroll_top().offset_in_item, px(0.));
    assert_eq!(
        cx.debug_bounds("prompt-1-51").unwrap().size.height,
        max_height
    );
}

#[gpui::test]
fn a_chat_that_ends_out_of_sight_is_unread_until_its_end_is_reached(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (view, cx) = long_chat(cx, &root);
    let following =
        |cx: &mut gpui::VisualTestContext| view.read_with(cx, |d, _| d.tabs[&1].following());

    // Watching the end of the transcript as the run finishes is reading it.
    assert!(following(cx));
    assert!(!finish(&view, 0, false, cx));
    assert!(cx.debug_bounds("to-end-1").is_none());

    cx.update(|_, cx| view.update(cx, |d, cx| d.jump_to(1, 50, cx)));
    cx.run_until_parked();
    assert!(!following(cx));
    // Stopping a run is the operator's own doing.
    assert!(!finish(&view, 0, true, cx));
    assert!(finish(&view, 0, false, cx));
    assert!(cx.debug_bounds("chat-unread-0").is_some());
    assert_eq!(saved_unread(&root), serde_json::json!(["chat"]));

    // The arrow is in the selector's gutter, just under the last visible tick.
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(200));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let arrow = cx.debug_bounds("to-end-1").unwrap();
    let ticks = cx.debug_bounds("turn-selector-1").unwrap();
    assert!((arrow.center().x - ticks.center().x).abs() <= px(1.));
    assert!((px(0.)..=px(8.)).contains(&(arrow.top() - ticks.bottom())));

    cx.simulate_click(arrow.center(), Modifiers::default());
    cx.run_until_parked();
    assert!(following(cx));
    assert!(cx.debug_bounds("turn-tick-1-119").is_some());
    view.read_with(cx, |d, _| assert!(!d.chats[0].unread));
    assert_eq!(saved_unread(&root), serde_json::json!([]));
}

#[gpui::test]
fn a_mark_lasts_until_the_operator_comes_back_to_the_chat(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (view, cx) = long_chat(cx, &root);
    let unread = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |d, _| d.chats[0].unread);
    let toggle = |cx: &mut gpui::VisualTestContext| {
        let menu = cx.debug_bounds("chat-menu-0").unwrap();
        cx.simulate_click(menu.center(), Modifiers::default());
        cx.run_until_parked();
        cx.simulate_keystrokes("down down enter");
        cx.run_until_parked();
    };
    let away = |cx: &mut gpui::VisualTestContext| {
        cx.deactivate_window();
        cx.update(|w, _| w.activate_window());
        cx.run_until_parked();
    };

    // The chat is on screen at its end. Marking it must outlast the next frames.
    toggle(cx);
    assert!(unread(cx));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    away(cx);
    assert!(unread(cx));
    toggle(cx);
    assert!(!unread(cx));

    toggle(cx);
    for index in [1, 0] {
        assert!(unread(cx));
        cx.update(|w, cx| view.update(cx, |d, cx| d.select(index, w, cx)));
        cx.run_until_parked();
    }
    assert!(!unread(cx));

    // Nobody sees a run end in a window they have left.
    cx.deactivate_window();
    assert!(finish(&view, 0, false, cx));
    cx.update(|w, _| w.activate_window());
    cx.run_until_parked();
    assert!(!unread(cx));
}

#[gpui::test]
fn unread_chats_are_remembered_across_restarts(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    {
        let (view, cx) = long_chat(cx, &root);
        assert!(finish(&view, 1, false, cx));
        assert_eq!(saved_unread(&root), serde_json::json!(["other"]));
    }
    let home = support::home(&root);
    let store = support::chats_with(&home);
    for id in ["chat", "other"] {
        store.create(id, &support::binding(&root)).unwrap();
    }
    let options = ChatOptions {
        workspace: root.clone(),
        ..Default::default()
    };
    let start = Startup::load(home, options, None, store).unwrap();
    let mut view = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let desktop = cx.new(|cx| start.mount(window, cx));
        view = Some(desktop.clone());
        Root::new(desktop, window, cx)
    });
    let view = view.unwrap();
    cx.update(|w, _| w.activate_window());
    cx.run_until_parked();
    let other = view.read_with(cx, |d, _| {
        let other = d.conversation_index("other").unwrap();
        assert!(d.chats[other].unread);
        assert!(!d.chats[d.conversation_index("chat").unwrap()].unread);
        other
    });
    cx.update(|w, cx| view.update(cx, |d, cx| d.select(other, w, cx)));
    cx.run_until_parked();
    view.read_with(cx, |d, _| assert!(!d.chats[other].unread));
    assert_eq!(saved_unread(&root), serde_json::json!([]));
}

#[gpui::test]
fn the_completion_sound_is_off_until_switched_on(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    let options = ChatOptions {
        workspace: dir.path().to_owned(),
        ..Default::default()
    };
    let start = Startup::load(home.clone(), options, None, store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    assert!(!home.preferences().unwrap().completion_sound);
    cx.update(|w, cx| view.update(cx, |d, cx| d.open_settings(&OpenSettings, w, cx)));
    cx.run_until_parked();
    // Only Windows has a sound to offer.
    let switch = cx.debug_bounds("completion-sound");
    assert_eq!(switch.is_some(), cfg!(windows));
    if let Some(switch) = switch {
        let toggle = switch.origin + point(px(12.), switch.size.height / 2.);
        cx.simulate_click(toggle, Modifiers::default());
        cx.run_until_parked();
        assert!(home.preferences().unwrap().completion_sound);
    }
}
