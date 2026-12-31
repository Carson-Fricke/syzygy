use super::*;

#[gpui::test]
fn busy_send_menu_keeps_the_draft_until_confirmation(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let (view, cx) = busy_chat(cx, dir.path());
    cx.simulate_input("Review");
    cx.simulate_keystrokes("shift-enter");
    cx.simulate_input("this");
    let selection = |cx: &mut gpui::VisualTestContext| {
        view.read_with(cx, |d, cx| {
            let tab = &d.tabs[&d.focused];
            assert_eq!(tab.input.read(cx).value().as_ref(), "Review\nthis");
            assert!(d.chats[0].transcript.turns.is_empty());
            assert!(d.chats[0].queued.is_empty());
            tab.send_menu
        })
    };
    cx.simulate_keystrokes("enter");
    assert_eq!(selection(cx), Some(SendMode::Steer));
    let menu = cx.debug_bounds("send-menu-1").unwrap();
    let button = cx.debug_bounds("send-button-1").unwrap();
    assert!(menu.bottom() <= button.top(), "{menu:?} {button:?}");
    assert!((menu.right() - button.right()).abs() <= px(1.));
    for (key, mode) in [
        ("down", SendMode::Queue),
        ("up", SendMode::Steer),
        ("tab", SendMode::Queue),
        ("tab", SendMode::Steer),
        ("up", SendMode::Queue),
    ] {
        cx.simulate_keystrokes(key);
        assert_eq!(selection(cx), Some(mode), "{key}");
    }
    cx.simulate_keystrokes("escape");
    assert_eq!(selection(cx), None);
    cx.simulate_keystrokes("enter enter");
    view.read_with(cx, |d, cx| {
        assert_eq!(d.chats[0].transcript.turns.len(), 1);
        assert_eq!(d.chats[0].transcript.turns[0].prompt, "Review\nthis");
        assert!(d.tabs[&d.focused].input.read(cx).value().is_empty());
        assert!(d.chats[0].queued.is_empty());
    });
}

#[gpui::test]
fn queued_messages_wait_for_completion_and_leave_newer_drafts_alone(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let (view, cx) = busy_chat(cx, dir.path());
    cx.simulate_input("Later");
    let button = cx.debug_bounds("send-button-1").unwrap();
    cx.simulate_click(button.center(), Modifiers::default());
    cx.run_until_parked();
    let queue = cx.debug_bounds("send-Queue-1").unwrap();
    cx.simulate_mouse_move(queue.center(), None, Modifiers::default());
    view.read_with(cx, |d, _| {
        assert_eq!(d.tabs[&d.focused].send_menu, Some(SendMode::Queue));
    });
    cx.simulate_click(queue.center(), Modifiers::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("queued-0-0").is_some());
    cx.simulate_input("Last");
    cx.simulate_keystrokes("enter tab enter");
    cx.simulate_input("New draft");
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            let chat = &d.chats[0];
            assert_eq!(chat.queued.len(), 2);
            assert!(chat.submitted.is_none());
            assert!(
                d.store
                    .events("chat", 0)
                    .unwrap()
                    .iter()
                    .all(|e| !matches!(e.fact, runtime::engine::read::Fact::Input(_)))
            );
            let tab = d.focused;
            d.new_chat(&NewChat, w, cx);
            d.set_input("Different chat".into(), w, cx);
            d.receive(0, Update::Finished(Ok(Finish::Done)), w, cx);
            let chat = &d.chats[0];
            assert!(chat.busy);
            assert_eq!(chat.submitted.as_ref().unwrap().prompt, "Later");
            assert_eq!(chat.queued.len(), 1);
            assert_eq!(chat.queued[0].prompt.text, "Last");
            assert_eq!(d.tabs[&tab].input.read(cx).value().as_ref(), "New draft");
            assert_eq!(
                d.tabs[&d.focused].input.read(cx).value().as_ref(),
                "Different chat"
            );
        })
    });
}

#[gpui::test]
fn stopping_with_queued_input_does_not_restart_the_chat(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let (view, cx) = busy_chat(cx, dir.path());
    cx.simulate_input("Wait for me");
    cx.simulate_keystrokes("enter down enter");
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            assert_eq!(d.chats[0].queued.len(), 1);
            d.stop(0, cx);
            d.receive(0, Update::Finished(Ok(Finish::Done)), w, cx);
            let chat = &d.chats[0];
            assert!(!chat.busy && chat.queued.is_empty() && chat.submitted.is_none());
            assert_eq!(
                d.tabs[&d.focused].input.read(cx).value().as_ref(),
                "Wait for me"
            );
        })
    });
}

#[gpui::test]
fn a_failed_turn_preserves_both_queued_and_pending_input(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let (view, cx) = busy_chat(cx, dir.path());
    cx.simulate_input("Queued");
    cx.simulate_keystrokes("enter tab enter");
    cx.simulate_input("Pending");
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            // An input hook can still be running when the worker fails.
            d.tabs.get_mut(&d.focused).unwrap().checking_input = Some("checking".into());
            d.receive(0, Update::Finished(Err("offline".into())), w, cx);
            let chat = &d.chats[0];
            assert!(!chat.busy && chat.queued.is_empty() && chat.submitted.is_none());
            assert_eq!(chat.unsent[0].draft, "Queued");
            let tab = &d.tabs[&d.focused];
            assert!(tab.checking_input.is_none());
            assert_eq!(tab.input.read(cx).value().as_ref(), "Pending");
        })
    });
}
