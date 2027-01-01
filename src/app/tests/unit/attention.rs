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

    // The arrow fades in beside the composer, level with its controls.
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(200));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let arrow = cx.debug_bounds("to-end-1").unwrap();
    let composer = cx.debug_bounds("composer-1").unwrap();
    let send = cx.debug_bounds("send-button-1").unwrap();
    let pane = cx.debug_bounds("view-1").unwrap();
    assert!(
        pane.left() <= arrow.left() && arrow.right() <= composer.left(),
        "{arrow:?} {composer:?}"
    );
    assert!((arrow.center().y - send.center().y).abs() <= px(1.));

    cx.simulate_click(arrow.center(), Modifiers::default());
    cx.run_until_parked();
    assert!(following(cx));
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
