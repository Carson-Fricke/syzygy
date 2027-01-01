use super::*;
use crate::{Action, Cli, support};
use clap::Parser;
use core::prelude::v1::test;
use tempfile::tempdir;

#[path = "selector.rs"]
mod selector;

#[path = "attachments.rs"]
mod attachments_tests;

#[path = "attention.rs"]
mod attention_tests;

#[path = "composer.rs"]
mod composer_tests;

#[path = "workflow_chat.rs"]
mod workflow_chat;

pub(super) fn mount_desktop(
    cx: &mut gpui::TestAppContext,
    start: Startup,
) -> (Entity<Desktop>, &mut gpui::VisualTestContext) {
    cx.update(|cx| {
        gpui_component::init(cx);
        cx.bind_keys(shortcuts());
    });
    let mut view = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let desktop = cx.new(|cx| start.mount(window, cx));
        view = Some(desktop.clone());
        Root::new(desktop, window, cx)
    });
    cx.simulate_resize(size(px(1480.), px(940.)));
    (view.unwrap(), cx)
}

fn busy_chat<'a>(
    cx: &'a mut gpui::TestAppContext,
    dir: &std::path::Path,
) -> (Entity<Desktop>, &'a mut gpui::VisualTestContext) {
    let home = support::home(dir);
    let store = support::chats_with(&home);
    store.create("chat", &support::binding(dir)).unwrap();
    let start = Startup::load(home, ChatOptions::default(), Some("chat".into()), store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.chats[0].busy = true;
            d.focus_input(w, cx);
        });
    });
    (view, cx)
}

#[gpui::test]
fn submitted_prompt_renders_before_confirmation_and_survives_a_racing_input(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    store.create("chat", &support::binding(dir.path())).unwrap();
    let start = Startup::load(home, ChatOptions::default(), Some("chat".into()), store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.set_input("first".into(), w, cx);
            d.chats[0].busy = true;
            d.chats[0].submitted = Some(d.take_submission(
                Destination::Chat(0),
                "local".into(),
                "first".into(),
                w,
                cx,
            ));
            assert!(d.tabs[&d.focused].input.read(cx).value().is_empty());
            assert!(d.chats[0].transcript.turns.is_empty());
            cx.notify();
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("prompt-1-0").is_some());
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.set_input("second draft".into(), w, cx);
            let store = d.store.clone();
            store
                .engine()
                .send("chat", "other", "another writer", Value::Null)
                .unwrap();
            d.receive(0, Update::Changed("chat".into()), w, cx);
            assert!(d.chats[0].submitted.is_some());
            store
                .engine()
                .send("chat", "local", "first", Value::Null)
                .unwrap();
            let after = d.chats[0].transcript.position;
            let event = store.events("chat", after).unwrap().pop().unwrap();
            for _ in 0..2 {
                d.receive(0, Update::Committed(Box::new(event.clone())), w, cx);
            }
            assert!(d.chats[0].submitted.is_none());
            assert_eq!(d.chats[0].transcript.turns.len(), 2);
            assert_eq!(d.chats[0].transcript.turns[1].prompt, "first");
            d.receive(0, Update::Finished(Err("later failure".into())), w, cx);
            assert!(d.chats[0].unsent.is_empty());
            assert_eq!(
                d.tabs[&d.focused].input.read(cx).value().as_ref(),
                "second draft"
            );
        });
    });
}

#[gpui::test]
fn failed_submission_restores_the_original_without_overwriting_follow_up_text(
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
            let i = d.active;
            d.set_input("unsent".into(), w, cx);
            for newer in [false, true] {
                d.chats[i].busy = true;
                d.chats[i].submitted = Some(d.take_submission(
                    Destination::Chat(i),
                    "local".into(),
                    "unsent".into(),
                    w,
                    cx,
                ));
                if newer {
                    d.set_input("next".into(), w, cx);
                }
                d.receive(
                    i,
                    Update::Finished(Err("account unavailable".into())),
                    w,
                    cx,
                );
                assert!(d.chats[i].submitted.is_none());
                assert!(d.chats[i].transcript.turns.is_empty());
                assert_eq!(
                    d.tabs[&d.focused].input.read(cx).value().as_ref(),
                    if newer { "next" } else { "unsent" }
                );
                assert_eq!(d.chats[i].unsent.len(), usize::from(newer));
            }
            assert_eq!(d.chats[i].unsent[0].draft, "unsent");
        });
    });
}

#[gpui::test]
fn desktop_splits_share_events_but_keep_independent_drafts(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let log = Arc::new(runtime::storage::MemoryLog::default());
    let store = Chats::new(
        log.clone(),
        Arc::new(runtime::storage::MemoryFiles::default()),
        home.clone(),
    )
    .unwrap();
    let runner = runtime::engine::Engine::new(
        log.clone(),
        store.engine().workspace(),
        Arc::new(Review),
        Default::default(),
    )
    .unwrap();
    let binding = support::binding(dir.path());
    for key in ["first", "second"] {
        store.create(key, &binding).unwrap()
    }
    let Action::Chat { mut options, .. } = Cli::parse_from(["syzygy", "chat"]).command else {
        unreachable!()
    };
    options.workspace = dir.path().to_path_buf();
    let start = Startup::load(home.clone(), options.clone(), Some("first".into()), store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.set_input("first draft".into(), w, cx);
            d.watch(w, cx);
        })
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-\\");
    cx.run_until_parked();
    let left = cx.debug_bounds("composer-1").unwrap();
    let right = cx.debug_bounds("composer-2").unwrap();
    assert!(
        left.right() < right.left() && right.bottom() < px(940.) && left.size.width > px(300.),
        "{left:?} {right:?}"
    );
    let divider = cx.debug_bounds("sash-[]").unwrap();
    assert!(divider.size.height > px(850.));
    let grip = divider.center();
    let moved = grip + point(px(74.), px(0.));
    cx.simulate_mouse_down(grip, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(moved, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(moved, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    let resized = cx.debug_bounds("composer-1").unwrap();
    assert!(
        resized.size.width > left.size.width + px(60.),
        "{resized:?}"
    );
    // Less than 560px shared by both panes. Even a quick drag with no
    // intermediate move event must use the final mouse position.
    cx.simulate_resize(size(px(700.), px(940.)));
    cx.run_until_parked();
    let sash = cx.debug_bounds("sash-[]").unwrap();
    let start = sash.center() + point(px(3.), px(0.));
    let end = start - point(px(68.), px(0.));
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    let after = cx.debug_bounds("sash-[]").unwrap();
    assert!(
        (sash.left() - after.left() - px(68.)).abs() < px(2.),
        "{sash:?} {after:?}"
    );
    assert!(cx.update(|_, cx| view.read(cx).resizing.is_none()));
    cx.simulate_resize(size(px(1480.), px(940.)));
    cx.run_until_parked();
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            let ids = d.layout.visible();
            assert_eq!(ids.len(), 2);
            let (a, b) = (ids[0], ids[1]);
            assert_eq!(d.tabs[&a].page, d.tabs[&b].page);
            assert_eq!(d.tabs[&a].input.read(cx).value().as_ref(), "first draft");
            assert!(d.tabs[&b].input.read(cx).value().is_empty());
            d.set_input("second draft".into(), w, cx);
            d.clear_sent(a, "older draft", w, cx);
            assert_eq!(d.tabs[&a].input.read(cx).value().as_ref(), "first draft");
            d.clear_sent(a, "first draft", w, cx);
            assert_eq!(d.tabs[&b].input.read(cx).value().as_ref(), "second draft");
            d.open_page(1usize.into(), true, w, cx);
            assert_eq!(d.layout.visible().len(), 3);
            d.store
                .engine()
                .send("first", "input", "Shared input", Value::Null)
                .unwrap();
            d.receive(0, Update::Changed("first".into()), w, cx);
            assert_eq!(d.chats[0].transcript.turns.len(), 1);
            assert_eq!(d.chats[0].transcript.turns[0].prompt, "Shared input");
            let layout =
                std::fs::read_to_string(home.directory.join("desktop-layout.json")).unwrap();
            assert!(!layout.contains("draft") && !layout.contains("Shared input"));
            d.close_tab(b, w, cx);
            assert!(d.tabs[&b].confirm_close);
            d.close_tab(b, w, cx);
            assert_eq!(d.layout.visible().len(), 2);
        })
    });
    cx.run_until_parked();
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.chats[1].busy = true;
            d.set_input("Message for second".into(), w, cx);
        })
    });
    cx.simulate_keystrokes("enter enter");
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            assert_eq!(d.chats[1].transcript.turns[0].prompt, "Message for second");
            assert_eq!(d.chats[0].transcript.turns.len(), 1);
            assert!(d.tabs[&d.focused].input.read(cx).value().is_empty());
            d.chats[1].busy = false;
            d.quick_open(&QuickOpen, w, cx);
            d.search.update(cx, |s, cx| s.set_value("first", w, cx));
            assert_eq!(d.results(cx), [0]);
            d.dismiss(&Dismiss, w, cx);
            d.preset(3, w, cx);
            assert_eq!(d.layout.visible().len(), 3);
        })
    });
    cx.run_until_parked();
    let run = runner
        .launch(
            "first",
            runtime::engine::Launch::new("review", serde_json::json!({})),
        )
        .unwrap();
    runner.turn(&run.id).unwrap();
    // The first chat is visible but the second one owns keyboard focus.
    // No worker callback is involved in this out-of-process update.
    let timeout = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        if cx.update(|_, cx| !view.read(cx).chats[0].transcript.runs.is_empty()) {
            break;
        }
        assert!(
            std::time::Instant::now() < timeout,
            "unfocused chat did not update"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            assert_eq!(d.chats[0].transcript.runs, vec![(0, run.id.clone())]);
            let index = d.chats.iter().position(|c| c.id == run.id).unwrap();
            assert_eq!(d.chats[index].parent, Some(0));
            assert_eq!(
                d.chats[index].workflow.as_ref().unwrap().phases(),
                ["verify", "done"]
            );
            d.preset(1, w, cx);
            d.select(0, w, cx);
            d.open_page(index.into(), true, w, cx);
            d.open_page(
                tabs::Page {
                    index,
                    phase: Some(tabs::PhaseView {
                        name: "verify".into(),
                        attempt: Some(1),
                    }),
                },
                true,
                w,
                cx,
            );
            assert!(d.destination(d.focused).is_none());
        })
    });
    cx.run_until_parked();
    // Restore a real window from the same engine data and presentation file.
    let store = Chats::new(
        log,
        Arc::new(runtime::storage::MemoryFiles::default()),
        home.clone(),
    )
    .unwrap();
    let start = Startup::load(home, options, None, store).unwrap();
    cx.update(|w, cx| {
        let reopened = cx.new(|cx| start.mount(w, cx));
        let d = reopened.read(cx);
        assert_eq!(d.layout.visible().len(), 3);
        assert_eq!(
            d.tabs[&d.focused].page.phase.as_ref().unwrap().attempt,
            Some(1)
        );
        assert!(d.chats.iter().all(|c| c.options.is_none()));
    });
    let origin = cx.debug_bounds("tab-1").unwrap().center();
    let target = cx.debug_bounds("view-5").unwrap().center();
    cx.simulate_mouse_down(origin, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(
        origin + point(px(10.), px(0.)),
        MouseButton::Left,
        Modifiers::default(),
    );
    cx.simulate_mouse_move(target, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    cx.update(|_, cx| {
        let d = view.read(cx);
        assert_eq!(d.focused, 1);
        assert_eq!(d.layout.visible().len(), 3);
        assert_eq!(d.layout.visible()[1], 1);
    });
}

fn work_chat(dir: &tempfile::TempDir, script: &Arc<support::Script>) -> Startup {
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("main.rs"), "fn main() {}").unwrap();
    let home = support::home(&root);
    let store = support::chats_with(&home);
    let binding = support::binding(&root);
    store.create("chat", &binding).unwrap();
    for (id, prompt) in [("first", "Read main.rs"), ("second", "Really?")] {
        let run = support::run(&binding, script, &Arc::default(), false);
        store
            .drive("chat", run, Some(Prompt::new(id, prompt)))
            .unwrap();
    }
    let options = ChatOptions {
        workspace: root,
        ..Default::default()
    };
    Startup::load(home, options, Some("chat".into()), store).unwrap()
}

#[gpui::test]
fn agent_launch_stays_visible_and_opens_the_child_in_either_pane(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (store, binding) = support::delegating(&root, "ask");
    let script = Arc::new(support::Script::default());
    let task = r#"{"description":"Count files","prompt":"Count the files.","subagent_type":"helper","run_in_background":false}"#;
    script.reply("one", "Checking.", &[("a", "Agent", task)]);
    script.child(vec![support::Step::Complete(support::reply(
        "child",
        "Four.",
        &[],
    ))]);
    script.reply("two", "Four files.", &[]);
    let run = support::run(&binding, &script, &Arc::default(), false);
    store
        .drive("chat", run, Some(Prompt::new("in", "Count files")))
        .unwrap();
    let child = store.engine().agents("chat").unwrap()[0].id().to_owned();
    let start = Startup::load(
        support::home(&root),
        ChatOptions {
            workspace: root,
            ..Default::default()
        },
        Some("chat".into()),
        store,
    )
    .unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.run_until_parked();
    let selector = "agent-1-helper-Done";
    let wide = cx.debug_bounds(selector).unwrap();
    assert_eq!(wide.size.height, px(36.));
    assert!(cx.debug_bounds("work-toggle-1-0").is_none());
    cx.update(|_, cx| {
        let desktop = view.read(cx);
        let work = desktop.chats[desktop.active].transcript.turn_work(0);
        let launch = work.groups().flat_map(|g| g.agents).next().unwrap();
        let transcript::Work::Spawn(agent) = launch else {
            panic!()
        };
        assert_eq!(agent.name, "helper");
        assert_eq!(agent.assignment, "Count files");
    });
    cx.simulate_click(wide.center(), Modifiers::default());
    cx.run_until_parked();
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            assert_eq!(d.chats[d.active].id, child);
            assert_eq!(d.layout.visible().len(), 1);
            d.navigate(false, w, cx);
        });
    });
    cx.run_until_parked();
    let row = cx.debug_bounds(selector).unwrap();
    cx.simulate_click(
        row.center(),
        Modifiers {
            shift: true,
            ..Default::default()
        },
    );
    cx.simulate_resize(size(px(1060.), px(900.)));
    cx.run_until_parked();
    cx.update(|_, cx| {
        let d = view.read(cx);
        assert_eq!(d.chats[d.active].id, child);
        assert_eq!(d.layout.visible().len(), 2);
    });
    assert!(cx.debug_bounds(selector).unwrap().size.height >= px(48.));
}

#[gpui::test]
fn agent_messages_stay_on_one_line_until_opened(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (store, binding) = support::delegating(&root, "ask");
    let script = Arc::new(support::Script::default());
    let task = r#"{"description":"Count files","prompt":"Count the files.","subagent_type":"helper","run_in_background":false}"#;
    script.reply("one", "Checking.", &[("a", "Agent", task)]);
    let load = r#"{"query":"select:SendMessage"}"#;
    script.child(vec![support::Step::Complete(support::reply(
        "load",
        "",
        &[("load", "ToolSearch", load)],
    ))]);
    let long = "Found **three** so far. ".repeat(12);
    let long = long.trim_end();
    let first = serde_json::json!({"to": "main", "message": long, "summary": "Progress"});
    let second = r#"{"to":"main","message":"All <done>","summary":"Finished"}"#;
    script.child(vec![support::Step::Complete(support::reply(
        "send",
        "",
        &[
            ("m1", "SendMessage", &first.to_string()),
            ("m2", "SendMessage", second),
        ],
    ))]);
    script.child(vec![support::Step::Complete(support::reply(
        "child",
        "Four.",
        &[],
    ))]);
    script.reply("two", "Four files.", &[]);
    let drive = |id: &str, text: &str| {
        let run = support::run(&binding, &script, &Arc::default(), false);
        store
            .drive("chat", run, Some(Prompt::new(id, text)))
            .unwrap();
    };
    drive("in", "Count files");
    // The same text from the operator is only text.
    let typed = "<teammate-message teammate_id=\"x\">\nHello\n</teammate-message>";
    script.reply("three", "Understood.", &[]);
    drive("typed", typed);
    let child = store.engine().agents("chat").unwrap()[0].id().to_owned();
    let start = Startup::load(
        support::home(&root),
        ChatOptions {
            workspace: root,
            ..Default::default()
        },
        Some("chat".into()),
        store,
    )
    .unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.simulate_resize(size(px(1140.), px(900.)));
    cx.run_until_parked();
    view.read_with(cx, |d, _| {
        let turns = &d.chats[d.active].transcript.turns;
        let shown: Vec<_> = turns
            .iter()
            .map(|t| (t.sender.as_deref(), t.prompt.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                (None, "Count files"),
                (Some(child.as_str()), long),
                (Some(child.as_str()), "All <done>"),
                (None, typed),
            ]
        );
    });

    // Both sit on the right, one line each and close together.
    let prompt = cx.debug_bounds("prompt-1-0").unwrap();
    let long_line = cx.debug_bounds("message-1-1").unwrap();
    let short_line = cx.debug_bounds("message-1-2").unwrap();
    assert!(cx.debug_bounds("prompt-1-1").is_none());
    assert!(cx.debug_bounds("prompt-1-2").is_none());
    assert!(cx.debug_bounds("prompt-1-3").is_some());
    for line in [long_line, short_line] {
        assert_eq!(line.size.height, px(32.));
        assert!((line.right() - prompt.right()).abs() <= px(1.), "{line:?}");
    }
    assert!(short_line.size.width < long_line.size.width);
    let gap = short_line.top() - long_line.bottom();
    assert!(gap > px(0.) && gap < px(12.), "{gap:?}");
    // The sender's name fits even when its message is short.
    assert!(short_line.size.width > px(130.), "{short_line:?}");

    cx.simulate_click(long_line.center(), Modifiers::default());
    cx.run_until_parked();
    let text = cx.debug_bounds("message-text-1-1").unwrap();
    assert!(text.size.height > px(40.), "{text:?}");
    assert!(cx.debug_bounds("message-text-1-2").is_none());
    let pushed = cx.debug_bounds("message-1-2").unwrap();
    assert!(pushed.top() > text.bottom());

    // Opened text can be copied. The closed message in between is left out.
    let reply = cx.debug_bounds("reply-1-2").unwrap();
    cx.simulate_mouse_down(
        text.origin + point(px(2.), px(6.)),
        MouseButton::Left,
        Modifiers::default(),
    );
    cx.simulate_mouse_move(reply.center(), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(reply.center(), MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-c"
    } else {
        "ctrl-c"
    });
    let copied = cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(copied, Some(format!("{long}\n\nFour files.")));

    // The header folds it again, except on the link to the agent's chat.
    let header = cx.debug_bounds("message-1-1").unwrap();
    cx.simulate_click(
        point(header.left() + px(20.), header.center().y),
        Modifiers::default(),
    );
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("message-1-2").unwrap(), short_line);
    cx.simulate_click(long_line.center(), Modifiers::default());
    cx.run_until_parked();
    let link = cx.debug_bounds("message-chat-1-1").unwrap();
    cx.simulate_click(link.center(), Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |d, _| {
        assert_eq!(d.chats[d.active].id, child);
        assert!(d.tabs[&1].messages.contains(&(0, 1)));
        // What starts an agent's work is its assignment.
        assert_eq!(d.chats[d.active].transcript.turns[0].sender, None);
    });
}

#[gpui::test]
fn a_single_work_group_opens_in_one_click_with_or_without_an_update(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let script = Arc::new(support::Script::default());
    let read = r#"{"file_path":"main.rs"}"#;
    script.reply("first-read", "", &[("c1", "Read", read)]);
    script.reply("first-answer", "No code in main.", &[]);
    script.reply("check", "Checking.", &[("c2", "Read", read)]);
    script.reply("retry", "", &[("c3", "Read", read)]);
    script.reply("second-answer", "Yes.", &[]);
    let (_view, cx) = mount_desktop(cx, work_chat(&dir, &script));
    cx.run_until_parked();
    for (outer, inner, tool) in [
        ("work-toggle-1-0", "group-toggle-1-0-0", "tool-toggle-1-0-0"),
        ("work-toggle-1-1", "group-toggle-1-1-1", "tool-toggle-1-1-1"),
    ] {
        let toggle = cx.debug_bounds(outer).unwrap();
        assert!(cx.debug_bounds(tool).is_none());
        cx.simulate_click(toggle.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds(inner).is_none());
        let call = cx.debug_bounds(tool).unwrap();
        assert!(call.top() >= toggle.bottom());
    }
    let call = cx.debug_bounds("tool-toggle-1-1-1").unwrap();
    assert!(cx.debug_bounds("update-1-1-1").unwrap().bottom() <= call.top());
    assert!(cx.debug_bounds("tool-toggle-1-1-2").unwrap().top() >= call.bottom());
    cx.simulate_click(call.center(), Modifiers::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("tool-details-1-1-1").is_some());
}

#[gpui::test]
fn a_blocked_chat_shows_its_failure_once_and_past_notices_stay_folded(
    cx: &mut gpui::TestAppContext,
) {
    use runtime::contracts::model::ProviderError;
    let dir = tempdir().unwrap();
    let script = Arc::new(support::Script::default());
    // The fragment that hit the output limit folds away with the work.
    script.then(vec![
        support::Step::Text("Fragment"),
        support::Step::Refuse(ProviderError::truncated("Output limit")),
    ]);
    script.reply("first", "Done.", &[]);
    script.then(vec![support::Step::Refuse(
        ProviderError::rejected("unknown field").with_status(400),
    )]);
    let (view, cx) = mount_desktop(cx, work_chat(&dir, &script));
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.chats[0].busy = true;
            let reason = d.chats[0].transcript.turns[1].fault.clone().unwrap().detail;
            d.receive(0, Update::Finished(Ok(Finish::Blocked(reason))), w, cx);
            assert!(d.chats[0].error.is_some());
        });
    });
    cx.run_until_parked();
    let fault = cx.debug_bounds("fault-1-1").unwrap();
    assert!(fault.top() >= cx.debug_bounds("prompt-1-1").unwrap().bottom());
    assert!(fault.size.height < px(60.), "{fault:?}");
    assert!(cx.debug_bounds("chat-error").is_none());
    assert!(cx.debug_bounds("fault-1-0").is_none());
    let notice = "notice-1-0-0";
    assert!(cx.debug_bounds(notice).is_none());
    let toggle = cx.debug_bounds("work-toggle-1-0").unwrap();
    cx.simulate_click(toggle.center(), Modifiers::default());
    cx.run_until_parked();
    let row = cx.debug_bounds(notice).unwrap();
    assert_eq!(row.size.height, px(25.));
    assert!(cx.debug_bounds("notice-details-1-0-0").is_none());
    cx.simulate_click(row.center(), Modifiers::default());
    cx.run_until_parked();
    let details = cx.debug_bounds("notice-details-1-0-0").unwrap();
    assert!(details.top() >= row.bottom());
    assert!(details.bottom() <= cx.debug_bounds("reply-1-0").unwrap().top());
    // Any other error still belongs above the composer.
    cx.update(|_, cx| {
        view.update(cx, |d, cx| {
            d.chats[0].error = Some("The database is unavailable".into());
            cx.notify();
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("chat-error").is_some());
}

#[gpui::test]
fn a_failed_agent_gives_its_reason_below_its_row(cx: &mut gpui::TestAppContext) {
    use runtime::contracts::model::ProviderError;
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (store, binding) = support::delegating(&root, "ask");
    let script = Arc::new(support::Script::default());
    let task = r#"{"description":"Count files","prompt":"Count.","subagent_type":"helper","run_in_background":true}"#;
    script.reply("one", "Checking.", &[("a", "Agent", task)]);
    script.reply("two", "Started.", &[]);
    script.reply("three", "It failed.", &[]);
    script.child(vec![support::Step::Refuse(
        ProviderError::rejected("no such model").with_status(404),
    )]);
    let run = support::run(&binding, &script, &Arc::default(), false);
    store
        .drive("chat", run, Some(Prompt::new("in", "Count files")))
        .unwrap();
    let options = ChatOptions {
        workspace: root.clone(),
        ..Default::default()
    };
    let start = Startup::load(support::home(&root), options, Some("chat".into()), store).unwrap();
    let (_view, cx) = mount_desktop(cx, start);
    cx.run_until_parked();
    let row = cx.debug_bounds("agent-1-helper-Failed").unwrap();
    let problem = cx.debug_bounds("agent-problem-1-helper").unwrap();
    assert!(problem.top() >= row.top() + px(36.) && problem.bottom() <= row.bottom());
    assert!(problem.right() <= row.right());
}

#[gpui::test]
fn markdown_cells_wrap_prose_and_code_and_copy_across_columns(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let script = Arc::new(support::Script::default());
    script.reply("first", "Reviewing.", &[]);
    let path = "engine/agent/conversations/phase/retry/changes/engine/read.rs";
    let benefit =
        "Restores ownership and consolidates operations behind a single public interface.";
    script.reply("answer", "| Change | Expected benefit |\n|---|---|\n\
        | `engine/agent/conversations/phase/retry/changes/engine/read.rs` | **Restores** ownership and consolidates operations behind a single public interface. |\n\
        | Done | ✅ 👩🏽‍💻 |", &[]);
    let (_view, cx) = mount_desktop(cx, work_chat(&dir, &script));
    cx.run_until_parked();
    let wide = cx.debug_bounds("cell-1-1-0-1-0").unwrap();
    cx.simulate_resize(size(px(760.), px(940.)));
    cx.run_until_parked();
    let left = cx.debug_bounds("cell-1-1-0-1-0").unwrap();
    let right = cx.debug_bounds("cell-1-1-0-1-1").unwrap();
    let next = cx.debug_bounds("cell-1-1-0-2-0").unwrap();
    assert!(left.size.height > wide.size.height, "{left:?} vs {wide:?}");
    assert_eq!(left.size.height, right.size.height);
    assert!(next.top() >= left.bottom() - px(1.));
    let from = left.origin + point(px(11.), px(7.));
    let to = right.bottom_right() - point(px(12.), px(10.));
    cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-c"
    } else {
        "ctrl-c"
    });
    let copied = cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(copied, Some(format!("{path}\t{benefit}")));
}

#[gpui::test]
fn latest_update_actions_precede_tools_and_fork_at_the_displayed_text(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempdir().unwrap();
    let script = Arc::new(support::Script::default());
    let read = r#"{"file_path":"main.rs"}"#;
    script.reply("first", "Reading.", &[("c1", "Read", read)]);
    script.reply("update", "Checking **again**.", &[("c2", "Read", read)]);
    script.reply("silent", "", &[("c3", "Read", read)]);
    script.reply("answer", "Only in the original.", &[]);
    script.reply("next", "Yes.", &[]);
    let start = work_chat(&dir, &script);
    let events = start.store.events("chat", 0).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    // The user is looking at a live update. The backing log can already
    // have advanced by the time the user clicks.
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.chats[0].transcript = Transcript::default();
            d.chats[0].busy = true;
            for e in events {
                if matches!(&e.fact, runtime::engine::read::Fact::Reply(r) if r.completes()) {
                    break;
                }
                d.receive(0, Update::Committed(Box::new(e)), w, cx);
            }
            cx.notify();
        });
    });
    cx.run_until_parked();
    let update = cx.debug_bounds("update-1-0-3").unwrap();
    let tools = cx.debug_bounds("group-toggle-1-0-3").unwrap();
    let status = cx.debug_bounds("working-1-0").unwrap();
    assert!(status.right() <= tools.left());
    assert!((status.center().y - tools.center().y).abs() <= px(1.));
    cx.simulate_mouse_move(update.center(), None, Modifiers::default());
    cx.run_until_parked();
    let copy = cx.debug_bounds("copy-1-0").unwrap();
    let fork = cx.debug_bounds("fork-1-0").unwrap();
    for button in [copy, fork] {
        assert!(button.top() >= update.bottom() && button.bottom() <= tools.top());
    }
    cx.simulate_click(copy.center(), Modifiers::default());
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert_eq!(
            cx.read_from_clipboard().unwrap().text().as_deref(),
            Some("Checking **again**.")
        );
    });
    cx.simulate_click(fork.center(), Modifiers::default());
    cx.run_until_parked();
    cx.update(|_, cx| {
        let desktop = view.read(cx);
        let branch = &desktop.chats[desktop.active];
        assert_eq!(branch.parent, Some(0));
        assert_eq!(branch.transcript.inherited, 1);
        let turn = &branch.transcript.turns[0];
        assert_eq!(turn.summary.as_deref(), Some("Checking **again**."));
        assert_eq!(turn.work.len(), 2);
        assert_eq!(turn.through, branch.fork_at);
    });
}

#[gpui::test]
fn work_folds_between_prompt_and_reply_and_opens_per_pane(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let script = Arc::new(support::Script::default());
    script.reply(
        "silent",
        "",
        &[("c0", "Read", r#"{"file_path":"main.rs"}"#)],
    );
    script.reply(
        "r1",
        "Checking.",
        &[("c1", "Read", r#"{"file_path":"main.rs"}"#)],
    );
    script.reply(
        "again",
        "Checking again.",
        &[("c2", "Read", r#"{"file_path":"main.rs"}"#)],
    );
    script.reply("r2", "No code in main.", &[]);
    script.reply("r3", "Yes.", &[]);
    let start = work_chat(&dir, &script);
    let events = start.store.events("chat", 0).unwrap();
    let before_answer = events
        .iter()
        .position(
            |e| matches!(&e.fact, runtime::engine::read::Fact::Reply(reply) if reply.completes()),
        )
        .unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.split(1, layout::Axis::Across, w, cx);
            d.chats[0].transcript = Transcript::default();
            d.chats[0].busy = true;
            for e in &events[..before_answer] {
                d.receive(0, Update::Committed(Box::new(e.clone())), w, cx);
            }
            for fragment in ["```text\n", "No code"] {
                d.receive(
                    0,
                    Update::Output(runtime::contracts::OutputDelta {
                        channel: OutputChannel::Text,
                        text: fragment.into(),
                    }),
                    w,
                    cx,
                );
            }
            assert_eq!(d.chats[0].transcript.turns[0].partial, "```text\nNo code");
            cx.notify();
        });
    });
    cx.run_until_parked();
    let first = cx.debug_bounds("update-1-0-2").unwrap();
    let toggle = cx.debug_bounds("group-toggle-1-0-2").unwrap();
    let second = cx.debug_bounds("update-1-0-4").unwrap();
    let next = cx.debug_bounds("group-toggle-1-0-4").unwrap();
    let initial = cx.debug_bounds("group-toggle-1-0-0").unwrap();
    assert!(cx.debug_bounds("prompt-1-0").unwrap().bottom() <= initial.top());
    assert!(initial.bottom() <= first.top());
    assert!(cx.debug_bounds("tool-toggle-1-0-0").is_none());
    assert!(cx.debug_bounds("tool-toggle-1-0-4").is_none());
    assert!(first.bottom() <= toggle.top() && toggle.bottom() <= second.top());
    assert!(second.bottom() <= next.top());
    assert!(next.bottom() <= cx.debug_bounds("stream-1-0").unwrap().top());
    assert!(
        cx.debug_bounds("working-1-0").unwrap().top()
            >= cx.debug_bounds("stream-1-0").unwrap().bottom()
    );
    assert_eq!(first.left(), second.left());
    assert!(cx.debug_bounds("work-1-0-2").is_none());
    cx.simulate_click(toggle.center(), Modifiers::default());
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("update-1-0-2").unwrap(), first);
    let calls = cx.debug_bounds("work-1-0-2").unwrap();
    assert!(calls.top() >= toggle.bottom());
    assert!(calls.bottom() <= cx.debug_bounds("update-1-0-4").unwrap().top());
    assert!(cx.debug_bounds("tool-toggle-1-0-2").is_some());
    assert!(cx.debug_bounds("tool-toggle-1-0-4").is_none());
    assert!(cx.debug_bounds("work-2-0-2").is_none());
    let next = cx.debug_bounds("group-toggle-1-0-4").unwrap();
    cx.simulate_click(next.center(), Modifiers::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("tool-toggle-1-0-4").unwrap().top() >= next.bottom());
    assert_eq!(cx.debug_bounds("update-1-0-2").unwrap(), first);
    assert_eq!(cx.debug_bounds("work-1-0-2").unwrap(), calls);

    // The saved log finishes the stream and supplies a direct second answer.
    cx.update(|_, cx| {
        view.update(cx, |d, cx| {
            d.chats[0].refresh(&d.store).unwrap();
            cx.notify();
        });
    });
    cx.run_until_parked();
    let prompt = cx.debug_bounds("prompt-1-0").unwrap();
    let toggle = cx.debug_bounds("work-toggle-1-0").unwrap();
    let reply = cx.debug_bounds("reply-1-0").unwrap();
    assert!(prompt.left() > reply.left() && prompt.bottom() <= toggle.top());
    // GPUI retains debug bounds for removed elements between frames. The
    // gap to the answer measures whether the details still occupy space.
    assert!(toggle.bottom() <= reply.top() && reply.top() - toggle.bottom() < px(20.));
    assert!(cx.update(|_, cx| {
        view.read(cx).chats[0].transcript.turns[0]
            .partial
            .is_empty()
    }));
    assert!(cx.debug_bounds("prompt-1-1").is_some());
    assert!(cx.debug_bounds("work-toggle-1-1").is_none());
    assert!(cx.debug_bounds("reply-1-1").is_some());
    // The pointer is on turn 0, so turn 1 has no action buttons painted.
    assert!(cx.debug_bounds("fork-1-1").is_none());
    assert!(cx.debug_bounds("copy-1-1").is_none());
    cx.simulate_click(toggle.center(), Modifiers::default());
    cx.run_until_parked();
    let update = cx.debug_bounds("update-1-0-2").unwrap();
    assert!(update.top() >= toggle.bottom());
    let group = cx.debug_bounds("group-toggle-1-0-2").unwrap();
    let next_text = cx.debug_bounds("update-1-0-4").unwrap();
    let next_group = cx.debug_bounds("group-toggle-1-0-4").unwrap();
    assert!(update.bottom() <= group.top());
    assert!(group.bottom() <= cx.debug_bounds("work-1-0-2").unwrap().top());
    assert!(next_text.bottom() <= next_group.top());
    // The opened groups survive the outer fold and remain independent.
    let expanded_height = next_text.top();
    cx.simulate_click(group.center(), Modifiers::default());
    cx.run_until_parked();
    let next_text = cx.debug_bounds("update-1-0-4").unwrap();
    assert!(next_text.top() < expanded_height);
    assert_eq!(cx.debug_bounds("update-1-0-2").unwrap(), update);
    assert!(cx.debug_bounds("work-1-0-4").unwrap().top() >= next_text.bottom());
    cx.simulate_click(group.center(), Modifiers::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("work-2-0-2").is_none());
    assert!(cx.debug_bounds("reply-2-0").is_some());
    assert!(cx.debug_bounds("reply-1-0").unwrap().top() > reply.top());
    let tool = cx.debug_bounds("tool-toggle-1-0-2").unwrap();
    assert!(tool.size.height <= px(26.));
    assert!(cx.debug_bounds("tool-details-1-0-2").is_none());
    cx.simulate_click(tool.center(), Modifiers::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("tool-details-1-0-2").is_some());
    assert!(cx.debug_bounds("tool-details-2-0-2").is_none());
    cx.simulate_click(tool.center(), Modifiers::default());
    cx.run_until_parked();
    cx.simulate_click(toggle.center(), Modifiers::default());
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("reply-1-0").unwrap().top(), reply.top());
    assert_eq!(cx.debug_bounds("prompt-1-0").unwrap(), prompt);
    cx.simulate_mouse_move(reply.center(), None, Modifiers::default());
    cx.run_until_parked();
    let fork = cx.debug_bounds("fork-1-0").unwrap();
    assert!(fork.size.width <= px(26.));
    assert!(cx.debug_bounds("fork-2-0").is_none());
    let copy = cx.debug_bounds("copy-1-0").unwrap();
    assert!(copy.left() >= fork.right());
    assert!(cx.debug_bounds("copy-2-0").is_none());
    cx.simulate_mouse_move(copy.center(), None, Modifiers::default());
    cx.simulate_click(copy.center(), Modifiers::default());
    cx.run_until_parked();
    cx.update(|_, cx| {
        let expected = &view.read(cx).chats[0].transcript.turns[0].summary;
        assert_eq!(&cx.read_from_clipboard().unwrap().text(), expected);
    });
    assert_eq!(cx.debug_bounds("reply-1-0").unwrap(), reply);
    cx.simulate_mouse_move(fork.center(), None, Modifiers::default());
    cx.simulate_click(fork.center(), Modifiers::default());
    cx.run_until_parked();
    cx.update(|_, cx| {
        let desktop = view.read(cx);
        let branch = &desktop.chats[desktop.active];
        assert_eq!(branch.parent, Some(0));
        assert_eq!(branch.transcript.inherited, 1);
    });
}

#[gpui::test]
fn long_transcripts_render_the_visible_range_and_preserve_a_readers_position(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = support::home(&root);
    let store = support::chats_with(&home);
    let binding = support::binding(&root);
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
        workspace: root,
        ..Default::default()
    };
    let start = Startup::load(home, options, Some("chat".into()), store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.update(|_, cx| {
        view.update(cx, |d, cx| {
            d.chats[0].transcript = Transcript::default();
            d.chats[0].transcript.inherit(vec![events; 120]);
            cx.notify();
        })
    });
    cx.run_until_parked();
    let list = cx.update(|_, cx| view.read(cx).tabs[&1].turns.clone());
    assert_eq!(list.item_count(), 120);
    assert!(list.logical_scroll_top().item_ix > 100);
    assert!(cx.debug_bounds("reply-1-119").is_some());
    assert!(cx.debug_bounds("reply-1-50").is_none());
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.jump_to(1, 50, cx);
            d.archive_chat(1, w, cx);
            assert_eq!(d.active, 0);
            assert!(d.chats[1].archived && !d.chats[0].archived);
            d.archive_chat(1, w, cx);
            assert!(!d.chats[1].archived);
        })
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("chat-menu-0").is_some());
    assert!(cx.debug_bounds("reply-1-50").is_some());
    assert_eq!(list.logical_scroll_top().item_ix, 50);
    cx.update(|_, cx| {
        view.update(cx, |d, cx| {
            let follow = d.following();
            assert!(follow.is_empty());
            d.chats[0].refresh(&d.store).unwrap();
            d.follow(&follow);
            cx.notify();
        })
    });
    cx.run_until_parked();
    assert_eq!(list.item_count(), 121);
    assert_eq!(list.logical_scroll_top().item_ix, 50);

    // Move before the preview finishes fading in. Only the decoration moves.
    let first = cx.debug_bounds("turn-tick-1-50").unwrap();
    let next = cx.debug_bounds("turn-tick-1-51").unwrap();
    let resting = cx.debug_bounds("turn-mark-1-50").unwrap().size.width;
    cx.simulate_mouse_move(first.center(), None, Modifiers::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("turn-preview-1-50").is_some());
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(40));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let growing = cx.debug_bounds("turn-mark-1-50").unwrap().size.width;
    assert!(
        resting < growing && growing < px(33.),
        "{resting:?} -> {growing:?}"
    );
    cx.simulate_mouse_move(next.center(), None, Modifiers::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("turn-preview-1-51").is_some());
    assert_eq!(cx.debug_bounds("turn-tick-1-51").unwrap(), next);
    cx.simulate_click(next.center(), Modifiers::default());
    cx.run_until_parked();
    assert_eq!(list.logical_scroll_top().item_ix, 51);

    cx.update(|_, cx| {
        view.update(cx, |d, cx| {
            d.chats.extend((0..200).map(|i| Chat {
                title: format!("Saved chat {i}"),
                id: format!("saved-{i}"),
                workspace: 0,
                ..Chat::default()
            }));
            cx.notify();
        });
    });
    cx.run_until_parked();
    let idle = cx.debug_bounds("chat-title-201").unwrap();
    assert!(cx.debug_bounds("chat-menu-201").is_none());
    assert!(cx.debug_bounds("chat-title-100").is_none());
    cx.simulate_mouse_move(idle.center(), None, Modifiers::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("chat-menu-201").is_some());
    assert!(cx.debug_bounds("chat-menu-100").is_none());
}

#[gpui::test]
fn tab_strip_two_then_three_panes_both_dividers_resize(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = support::home(&root);
    let store = support::chats_with(&home);
    let binding = support::binding(&root);
    store.create("chat", &binding).unwrap();
    let options = ChatOptions {
        workspace: root,
        ..Default::default()
    };
    let start = Startup::load(home, options, Some("chat".into()), store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.run_until_parked();
    let presets = cx.debug_bounds("pane-presets").unwrap();
    cx.simulate_click(presets.center(), Modifiers::default());
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| view.read(cx).layout.visible().len()), 2);
    let single = cx.debug_bounds("sash-[]").unwrap();
    assert!(
        single.size.height > px(850.),
        "missing first split divider: {single:?}"
    );
    let line = cx.debug_bounds("sash-line-[]").unwrap();
    assert_eq!(line.size, size(px(1.), single.size.height));
    assert_eq!(line.center(), single.center());
    let start = point(single.center().x, single.top() + px(92.));
    let end = start + point(px(85.), px(0.));
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    assert!((cx.debug_bounds("sash-[]").unwrap().center().x - end.x).abs() < px(2.));
    let presets = cx.debug_bounds("pane-presets").unwrap();
    assert!(presets.left() > single.right());
    assert_eq!(
        presets.center().y,
        cx.debug_bounds("tab-2").unwrap().center().y
    );
    cx.simulate_click(
        point(presets.right() - px(12.), presets.center().y),
        Modifiers::default(),
    );
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| view.read(cx).layout.visible().len()), 3);
    let vertical = cx.debug_bounds("sash-line-[]").unwrap();
    let horizontal = cx.debug_bounds("sash-line-[true]").unwrap();
    assert_eq!(vertical.size, line.size);
    assert!(horizontal.size.width > px(550.) && horizontal.size.height == px(1.));
    for (name, delta) in [
        ("sash-[]", point(px(86.), px(0.))),
        ("sash-[true]", point(px(0.), px(-64.))),
        ("sash-[]", point(px(-94.), px(0.))),
    ] {
        let before = cx.debug_bounds(name).unwrap();
        let start = before.center()
            + if delta.x != px(0.) {
                point(px(0.), px(200.))
            } else {
                point(px(-120.), px(0.))
            };
        let end = start + delta;
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        assert!(
            cx.update(|_, cx| view.read(cx).resizing.is_some()),
            "could not grab {name}: {before:?}"
        );
        cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        let during = cx.debug_bounds(name).unwrap();
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        assert!(cx.update(|_, cx| view.read(cx).resizing.is_none()));
        let after = cx.debug_bounds(name).unwrap();
        assert!(
            (during.left() - before.left() - delta.x).abs() < px(2.)
                && (during.top() - before.top() - delta.y).abs() < px(2.),
            "{name} {before:?} → {during:?} wanted {end:?}"
        );
        assert_eq!(during, after);
    }
    cx.simulate_resize(size(px(720.), px(490.)));
    cx.run_until_parked();
    let menu = cx.debug_bounds("pane-menu").unwrap();
    assert!(menu.left() > cx.debug_bounds("sash-[]").unwrap().right());
    assert!(menu.right() <= px(720.));
    assert_eq!(
        menu.center().y,
        cx.debug_bounds("tab-2").unwrap().center().y
    );
    cx.simulate_click(menu.center(), Modifiers::default());
    cx.run_until_parked();
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    view.read_with(cx, |d, _| {
        assert_eq!(d.layout.visible().len(), 1);
        assert_eq!(d.layout.ids().len(), 3);
    });
}

#[test]
fn startup_queues_each_unattended_workflow_root_once_without_open_tabs() {
    use runtime::engine::Launch;
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    std::fs::write(home.directory.join("workflows.json"),
        r#"{"sample":{"version":"1","initial":"work","phases":[{"name":"work","routes":{"done":["end"]}},{"name":"end","outcome":"completed"}]}}"#).unwrap();
    let store = support::chats_with(&home);
    let binding = support::binding(dir.path());
    for id in ["unfinished", "busy", "stopped", "ordinary"] {
        store.create(id, &binding).unwrap();
    }
    let launch = || Launch::new("sample", serde_json::json!({}));
    for id in ["unfinished", "unfinished", "busy", "stopped"] {
        store.engine().launch(id, launch()).unwrap();
    }
    store.stop("stopped").unwrap();
    store
        .engine()
        .send("ordinary", "msg", "Hello", Value::Null)
        .unwrap();
    let _busy = store.claim_driver("busy").unwrap().unwrap();
    let start = Startup::load(
        home,
        ChatOptions {
            workspace: dir.path().to_owned(),
            ..Default::default()
        },
        None,
        store,
    )
    .unwrap();
    assert_eq!(
        start
            .resume
            .iter()
            .map(|&i| start.chats[i].id.as_str())
            .collect::<Vec<_>>(),
        ["unfinished"]
    );
}

#[gpui::test]
fn workflow_panes_only_inspect_and_the_graph_pans_and_zooms(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let log = Arc::new(runtime::storage::MemoryLog::default());
    let store = Chats::new(
        log.clone(),
        Arc::new(runtime::storage::MemoryFiles::default()),
        home.clone(),
    )
    .unwrap();
    store.create("chat", &support::binding(dir.path())).unwrap();
    let runner = runtime::engine::Engine::new(
        log,
        store.engine().workspace(),
        Arc::new(Review),
        Default::default(),
    )
    .unwrap();
    let run = runner
        .launch(
            "chat",
            runtime::engine::Launch::new("review", serde_json::json!({})),
        )
        .unwrap();
    runner.turn(&run.id).unwrap();
    let start = Startup::load(home, ChatOptions::default(), Some("chat".into()), store).unwrap();
    let index = start.chats.iter().position(|c| c.id == run.id).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    let id = cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            assert!(d.destination(d.focused).is_some());
            d.select(index, w, cx);
            assert!(d.destination(d.focused).is_none());
            d.focused
        })
    });
    cx.run_until_parked();
    assert_eq!(id, 2);
    assert!(cx.debug_bounds("composer-2").is_none());
    let frame = cx.debug_bounds("graph-2").unwrap();
    let report = cx.debug_bounds("workflow-inspector-2").unwrap();
    assert!(frame.size.height > px(200.) && frame.bottom() <= report.top());
    let board = "workflow-board-2";
    let fitted = cx.debug_bounds(board).unwrap();
    assert!(fitted.size.width > px(100.) && frame.contains(&fitted.center()));
    let start = cx.debug_bounds("graph-node-2-done").unwrap().center();
    let offset = point(px(60.), px(-25.));
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(start + offset, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    cx.simulate_mouse_up(start + offset, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    let moved = cx.debug_bounds(board).unwrap();
    assert_eq!(moved.origin, fitted.origin + offset);
    assert!(cx.debug_bounds("selected-phase").is_none());
    let anchor = frame.center() + point(px(46.), px(-18.));
    cx.simulate_event(ScrollWheelEvent {
        position: anchor,
        delta: ScrollDelta::Lines(point(0., 3.)),
        ..Default::default()
    });
    cx.run_until_parked();
    let zoomed = cx.debug_bounds(board).unwrap();
    let scale = zoomed.size.width / moved.size.width;
    assert!(scale > 1.);
    let expected = anchor + (moved.origin - anchor) * scale;
    assert!(
        (zoomed.origin - expected).magnitude() < 2.,
        "{zoomed:?} {expected:?}"
    );
    let fit = cx.debug_bounds("graph-control-2").unwrap().center();
    cx.simulate_click(fit, Modifiers::default());
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds(board).unwrap(), fitted);
    cx.simulate_click(start, Modifiers::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("selected-phase").is_some());
    let phase = cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.open_page(
                tabs::Page {
                    index,
                    phase: Some(tabs::PhaseView {
                        name: "verify".into(),
                        attempt: None,
                    }),
                },
                false,
                w,
                cx,
            );
            assert!(d.destination(d.focused).is_none());
            d.focused
        })
    });
    cx.run_until_parked();
    assert_eq!(phase, 3);
    assert!(cx.debug_bounds("composer-3").is_none());
}

struct Review;
impl runtime::engine::Host for Review {
    fn workflow(
        &self,
        _: &str,
    ) -> std::result::Result<Option<Arc<runtime::engine::Definition>>, runtime::engine::HostError>
    {
        use runtime::engine::{Definition, Outcome, Phase};
        let review = Definition::new(
            "review",
            "1",
            "verify",
            vec![
                Phase::deterministic("verify"),
                Phase::terminal("done", Outcome::Completed),
            ],
        )
        .route("verify", "pass", &["done"])
        .with_extension(Arc::new(Review));
        Ok(Some(Arc::new(review)))
    }
}
impl runtime::engine::Extension for Review {
    fn execute(&self, _: &runtime::engine::PhaseInput) -> std::result::Result<Value, String> {
        Ok(serde_json::json!({"verified":true}))
    }
}

#[gpui::test]
fn drag_selects_literal_prompt_text(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = support::home(&root);
    let store = support::chats_with(&home);
    let binding = support::binding(&root);
    store.create("chat", &binding).unwrap();
    let script = Arc::new(support::Script::default());
    let prompt = "Keep  <b> & **bold**\n    code(\u{1f33f})";
    script.reply("r", "Understood.", &[]);
    store
        .drive(
            "chat",
            support::run(&binding, &script, &Arc::default(), false),
            Some(Prompt::new("first", prompt)),
        )
        .unwrap();
    script.reply("r2", "Done.", &[]);
    store
        .drive(
            "chat",
            support::run(&binding, &script, &Arc::default(), false),
            Some(Prompt::new("second", "Again?")),
        )
        .unwrap();
    let start = Startup::load(
        home,
        ChatOptions {
            workspace: root,
            ..Default::default()
        },
        Some("chat".into()),
        store,
    )
    .unwrap();
    let (_, cx) = mount_desktop(cx, start);
    cx.run_until_parked();
    let bubble = cx.debug_bounds("prompt-1-0").unwrap();
    let start = bubble.origin + point(px(6.), px(6.));
    let end = bubble.bottom_right() - point(px(4.), px(4.));
    let answer = cx.debug_bounds("reply-1-0").unwrap();
    let reply = answer.center();
    let last = cx.debug_bounds("reply-1-1").unwrap().center();
    for (from, to, expected) in [
        (start, end, prompt.to_owned()),
        (end, start, prompt.to_owned()),
        (
            start,
            last,
            format!("{prompt}\n\nUnderstood.\n\nAgain?\n\nDone."),
        ),
        (
            point(answer.left() + px(1.), reply.y),
            reply,
            "Understood.".into(),
        ),
        (start, reply, format!("{prompt}\n\nUnderstood.")),
        (reply, start, format!("{prompt}\n\nUnderstood.")),
    ] {
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string(String::new())));
        let (start, end) = (from, to);
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-c"
        } else {
            "ctrl-c"
        });
        let copied = cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(copied, Some(expected), "{bubble:?} {from:?} -> {to:?}");
    }
}

#[gpui::test]
fn composer_clips_only_the_chat_title_across_split_resizes(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let name = "workspace-with-a-full-display-name";
    let root = dir.path().join(name);
    std::fs::create_dir(&root).unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    store.create("chat", &support::binding(&root)).unwrap();
    let start = Startup::load(
        home,
        ChatOptions {
            workspace: root,
            ..Default::default()
        },
        Some("chat".into()),
        store,
    )
    .unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.update(|w, cx| view.update(cx, |d, cx| d.split(1, layout::Axis::Across, w, cx)));
    cx.simulate_resize(size(px(2000.), px(940.)));
    let rename = |cx: &mut gpui::VisualTestContext, name: &str, status: &str| {
        cx.update(|_, cx| {
            view.update(cx, |d, cx| {
                d.chats[0].status = status.into();
                d.rename_chat(0, name).unwrap();
                assert_eq!(
                    d.store.engine().chat("chat").unwrap().attributes["title"],
                    name
                );
                cx.notify();
            })
        });
        cx.run_until_parked();
    };
    let natural = cx.update(|window, _| {
        let mut run = window.text_style().to_run(name.len());
        run.font = font(".SystemUIFont");
        run.font.weight = FontWeight::MEDIUM;
        window
            .text_system()
            .shape_line(name.into(), px(12.), &[run], None)
            .width
            .ceil()
    });
    assert!(natural > px(142.));
    for (status, long) in [
        ("", "Review the workspace changes ".repeat(5)),
        ("active", "W".repeat(160)),
    ] {
        rename(cx, "Plan", status);
        let workspace = cx.debug_bounds("location-workspace-1").unwrap();
        let slash = cx.debug_bounds("location-slash-1").unwrap();
        let short = cx.debug_bounds("location-title-1").unwrap();
        let controls = cx.debug_bounds("location-controls-1").unwrap();
        let badge = cx.debug_bounds("location-status-1");
        assert_eq!(workspace.size.width, natural);
        assert_eq!(cx.debug_bounds("location-line-1").unwrap(), short);
        assert_eq!(badge.is_some(), !status.is_empty());
        if let Some(badge) = badge {
            assert_eq!(badge.left() - short.right(), short.left() - slash.right());
        }

        rename(cx, long.trim_end(), status);
        assert_eq!(cx.debug_bounds("location-workspace-1").unwrap(), workspace);
        assert_eq!(cx.debug_bounds("location-slash-1").unwrap(), slash);
        assert_eq!(cx.debug_bounds("location-controls-1").unwrap(), controls);
        let line = cx.debug_bounds("location-line-1").unwrap();
        assert_eq!(line.size.height, short.size.height);
        assert_eq!(line.left(), short.left());

        // Keep the long title mounted while the split crosses the breakpoint
        // in both directions and eventually runs out of space for the prefix.
        let start = cx.debug_bounds("sash-[]").unwrap().center();
        for shift in [0., 290., 310., 400., 460., 600., 310., 290., 0.] {
            let grip = cx.debug_bounds("sash-[]").unwrap().center();
            let moved = start - point(px(shift), px(0.));
            cx.simulate_mouse_down(grip, MouseButton::Left, Modifiers::default());
            cx.simulate_mouse_move(moved, MouseButton::Left, Modifiers::default());
            cx.simulate_mouse_up(moved, MouseButton::Left, Modifiers::default());
            cx.run_until_parked();

            let input = cx.debug_bounds("composer-1").unwrap();
            let location = cx.debug_bounds("chat-location-1").unwrap();
            let controls = cx.debug_bounds("location-controls-1").unwrap();
            let prefix = cx.debug_bounds("location-workspace-1").unwrap();
            let separator = cx.debug_bounds("location-slash-1").unwrap();
            let title = cx.debug_bounds("location-title-1").unwrap();
            let text = cx.debug_bounds("location-line-1").unwrap();
            let current = cx.debug_bounds("location-status-1");
            eprintln!(
                "{shift} input={:?} location={:?} workspace={:?} slash={:?} title={:?} badge={:?}",
                input.size.width, location, prefix, separator, title, current
            );
            assert_eq!(input.size.width < px(490.), shift >= 310.);
            if input.size.width < px(490.) {
                assert!(location.bottom() <= controls.top());
            } else {
                assert!(location.right() <= controls.left());
            }
            assert_eq!(current.map(|b| b.size), badge.map(|b| b.size));
            let end = current.map_or(location.right(), |b| {
                assert!(b.right() <= location.right());
                b.left()
            });
            assert!(prefix.right() < separator.left() && separator.right() < title.left());
            assert_eq!(separator.size, slash.size);
            assert_eq!(prefix.size.height, workspace.size.height);
            assert_eq!(text.size, line.size);
            assert_eq!(text.left(), title.left());
            assert!(text.right() > title.right() && title.right() <= end);
            if shift == 600. {
                assert!(prefix.size.width < natural);
                assert_eq!(title.size.width, px(0.));
            } else {
                assert_eq!(prefix.size.width, natural);
            }
        }

        rename(cx, "Plan", status);
        assert_eq!(cx.debug_bounds("location-title-1").unwrap(), short);
        assert_eq!(cx.debug_bounds("location-line-1").unwrap(), short);
        assert_eq!(cx.debug_bounds("location-status-1"), badge);
    }
}

#[gpui::test]
fn running_chat_keeps_rename_available_in_the_sidebar(cx: &mut gpui::TestAppContext) {
    use gpui_component::WindowExt;
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    store.create("chat", &support::binding(dir.path())).unwrap();
    let start = Startup::load(home, ChatOptions::default(), Some("chat".into()), store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.run_until_parked();
    let menu = cx.debug_bounds("chat-menu-0").unwrap();
    cx.update(|_, cx| {
        view.update(cx, |d, cx| {
            d.chats[0].busy = true;
            cx.notify();
        })
    });
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("chat-menu-0").unwrap(), menu);
    cx.simulate_click(menu.center(), Modifiers::default());
    cx.run_until_parked();
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    assert!(cx.update(|w, cx| w.has_active_dialog(cx)));
    // GPUI's test window doesn't run the next-frame focus callback.
    cx.simulate_keystrokes("tab");
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-a"
    } else {
        "ctrl-a"
    });
    cx.simulate_input("renamed");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(!cx.update(|w, cx| w.has_active_dialog(cx)));
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            assert!(d.chats[0].busy);
            assert_eq!(d.chats[0].title, "renamed");
            assert!(!d.chats[0].can_archive_or_delete());
            d.archive_chat(0, w, cx);
            d.confirm_delete(0, w, cx);
            assert!(!d.chats[0].archived && !w.has_active_dialog(cx));
            d.receive(0, Update::Finished(Ok(Finish::Done)), w, cx);
            assert_eq!(d.chats[0].title, "renamed");
            assert_eq!(
                d.store.engine().chat("chat").unwrap().attributes["title"],
                "renamed"
            );
            assert!(d.chats[0].can_archive_or_delete());
        })
    });
}

#[gpui::test]
fn dragging_a_chat_in_the_sidebar_reorders_it_for_later_sessions(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let start = || {
        let home = support::home(&root);
        let store = support::chats_with(&home);
        for id in ["a", "b", "c"] {
            store.create(id, &support::binding(&root)).unwrap();
        }
        let options = ChatOptions {
            workspace: root.clone(),
            ..Default::default()
        };
        Startup::load(home, options, Some("c".into()), store).unwrap()
    };
    let tops = |cx: &mut gpui::VisualTestContext| {
        ["chat-title-0", "chat-title-1", "chat-title-2"]
            .map(|title| cx.debug_bounds(title).unwrap().top())
    };
    let (view, cx) = mount_desktop(cx, start());
    cx.run_until_parked();
    let [a, b, c] = tops(cx);
    assert!(c < b && b < a);

    // The oldest chat goes to the top. A click without movement still opens it.
    let origin = cx.debug_bounds("chat-title-0").unwrap().center();
    let target = cx.debug_bounds("chat-title-2").unwrap().center();
    cx.simulate_mouse_down(origin, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(
        origin - point(px(0.), px(10.)),
        MouseButton::Left,
        Modifiers::default(),
    );
    cx.simulate_mouse_move(target, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    let [a, b, c] = tops(cx);
    assert!(a < c && c < b, "{a:?} {b:?} {c:?}");
    view.read_with(cx, |d, _| assert_eq!(d.active, 2));
    let moved = cx.debug_bounds("chat-title-0").unwrap().center();
    cx.simulate_click(moved, Modifiers::default());
    cx.run_until_parked();
    view.read_with(cx, |d, _| assert_eq!(d.active, 0));
    let layout = std::fs::read(root.join("desktop-layout.json")).unwrap();
    let layout: Value = serde_json::from_slice(&layout).unwrap();
    assert_eq!(layout["order"], serde_json::json!(["a", "c", "b"]));

    let start = start();
    let (_, cx) = cx.add_window_view(|window, cx| {
        let desktop = cx.new(|cx| start.mount(window, cx));
        Root::new(desktop, window, cx)
    });
    cx.simulate_resize(size(px(1480.), px(940.)));
    cx.run_until_parked();
    let [a, b, c] = tops(cx);
    assert!(a < c && c < b, "{a:?} {b:?} {c:?}");
}

#[gpui::test]
fn sidebar_titles_line_up_with_and_without_children(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    store.create("chat", &support::binding(dir.path())).unwrap();
    let start = Startup::load(home, ChatOptions::default(), Some("chat".into()), store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.update(|_, cx| {
        view.update(cx, |d, cx| {
            let chat = |title: &str| Chat {
                id: title.into(),
                title: title.into(),
                ..Chat::default()
            };
            d.chats.push(chat("Plain"));
            d.chats.push(Chat {
                parent: Some(0),
                fork_at: Some(1),
                ..chat("Fork")
            });
            d.chats.push(Chat {
                parent: Some(0),
                agent: true,
                children: vec![4],
                ..chat("Agent")
            });
            d.chats.push(Chat {
                parent: Some(3),
                agent: true,
                ..chat("Nested")
            });
            d.chats[0].children = vec![2, 3];
            cx.notify();
        })
    });
    cx.run_until_parked();
    let left = |cx: &mut gpui::VisualTestContext, id| cx.debug_bounds(id).unwrap().left();
    assert_eq!(left(cx, "chat-title-0"), left(cx, "chat-title-1"));
    assert!(cx.debug_bounds("chat-title-2").is_none());
    let toggle = cx.debug_bounds("chat-children-0").unwrap();
    cx.simulate_click(toggle.center(), Modifiers::default());
    cx.run_until_parked();
    assert!(left(cx, "chat-title-2") > left(cx, "chat-title-0"));
    assert_eq!(left(cx, "chat-title-2"), left(cx, "chat-title-3"));
}

#[gpui::test]
fn a_steering_message_marks_the_reply_it_cut_off(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = support::home(&root);
    let store = support::chats_with(&home);
    let binding = support::binding(&root);
    store.create("chat", &binding).unwrap();
    let script = Arc::new(support::Script::default());
    let gate = support::Gate::new();
    script.then(vec![
        support::Step::Gate(Arc::clone(&gate)),
        support::Step::Complete(support::reply("r1", "", &[])),
    ]);
    script.reply("r2", "Answering both.", &[]);
    std::thread::scope(|scope| {
        let drive = scope.spawn(|| {
            let run = support::run(&binding, &script, &Arc::default(), false);
            let first = Some(Prompt::new("first", "First question"));
            store.drive("chat", run, first).unwrap()
        });
        gate.reached();
        store
            .engine()
            .send("chat", "second", "Actually, this", serde_json::Value::Null)
            .unwrap();
        gate.open();
        drive.join().unwrap();
    });
    let start = Startup::load(
        home,
        ChatOptions {
            workspace: root,
            ..Default::default()
        },
        Some("chat".into()),
        store,
    )
    .unwrap();
    let (_, cx) = mount_desktop(cx, start);
    cx.run_until_parked();
    let first = cx.debug_bounds("prompt-1-0").unwrap();
    let mark = cx.debug_bounds("interrupted-1-1").unwrap();
    let second = cx.debug_bounds("prompt-1-1").unwrap();
    assert!(cx.debug_bounds("interrupted-1-0").is_none());
    assert!(first.bottom() < mark.top() && mark.bottom() < second.top());
    assert!(second.top() - mark.bottom() < px(8.), "{mark:?} {second:?}");
    // Nothing else is left between the two messages.
    assert!(cx.debug_bounds("fork-1-0").is_none());
    assert!(mark.top() - first.bottom() < px(40.), "{first:?} {mark:?}");
    assert!(cx.debug_bounds("reply-1-1").unwrap().top() > second.bottom());
}

#[gpui::test]
fn narrow_chat_wraps_and_keeps_rename_in_view(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::Builder::new()
        .prefix("workspace-with-a-long-name-")
        .tempdir()
        .unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = support::home(&root);
    let store = support::chats_with(&home);
    let binding = support::binding(&root);
    store.create("chat", &binding).unwrap();
    let script = Arc::new(support::Script::default());
    let prompt = "Walk me through this workspace and its main entry points.";
    script.reply("r", "# FCA workspace walkthrough\n\nA paragraph.", &[]);
    store
        .drive(
            "chat",
            support::run(&binding, &script, &Arc::default(), false),
            Some(Prompt::new("first", prompt)),
        )
        .unwrap();
    let start = Startup::load(
        home,
        ChatOptions {
            workspace: root,
            ..Default::default()
        },
        Some("chat".into()),
        store,
    )
    .unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.sidebar_width = Some(px(144.));
            d.split(1, layout::Axis::Across, w, cx);
        })
    });
    cx.simulate_resize(size(px(790.), px(900.)));
    cx.run_until_parked();
    for (input, location) in [
        ("composer-1", "chat-location-1"),
        ("composer-2", "chat-location-2"),
    ] {
        let input = cx.debug_bounds(input).unwrap();
        let location = cx.debug_bounds(location).unwrap();
        assert!(location.top() >= input.bottom());
    }
    let bubble = cx.debug_bounds("prompt-1-0").unwrap();
    let answer = cx.debug_bounds("reply-1-0").unwrap();
    let menu = cx.debug_bounds("chat-menu-0").unwrap();
    let title = cx.debug_bounds("chat-title-0").unwrap();
    assert!(
        title.right() <= menu.left() && menu.right() <= px(144.) && menu.size.width >= px(16.),
        "{title:?} {menu:?}"
    );
    assert!(
        bubble.size.height > px(58.) && bubble.bottom() <= answer.top(),
        "{bubble:?} {answer:?}"
    );
    assert!(
        answer.size.height > px(87.),
        "Heading should wrap. {answer:?}"
    );
    // Keep this chat visible in the first pane while another chat has focus.
    // Its title can use the entire menu slot until the pointer enters the row.
    cx.update(|w, cx| view.update(cx, |d, cx| d.new_in(0, w, cx)));
    cx.run_until_parked();
    let idle = cx.debug_bounds("chat-title-0").unwrap();
    assert_eq!(idle.left(), title.left());
    assert!(
        idle.right() >= menu.right() - px(1.) && idle.right() <= px(144.),
        "{idle:?} {menu:?}"
    );
    assert_eq!(idle.size.height, title.size.height);
    cx.simulate_mouse_move(idle.center(), None, Modifiers::default());
    cx.run_until_parked();
    let advance = |cx: &mut gpui::VisualTestContext, ms| {
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(ms));
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    };
    let actions = cx.debug_bounds("chat-menu-0").unwrap();
    advance(cx, 40);
    let moving = cx.debug_bounds("chat-title-0").unwrap();
    assert_eq!(moving.left(), idle.left());
    assert!(
        title.right() < moving.right() && moving.right() < idle.right(),
        "{title:?} {moving:?} {idle:?}"
    );
    advance(cx, 100);
    let hovered = cx.debug_bounds("chat-title-0").unwrap();
    assert_eq!(cx.debug_bounds("chat-menu-0").unwrap(), actions);
    assert_eq!(hovered.left(), idle.left());
    assert_eq!(hovered.size, title.size);
    assert!(hovered.right() <= actions.left());
    assert!(idle.right() >= actions.right(), "{idle:?} {actions:?}");
    assert!(idle.contains(&actions.center()));
    cx.simulate_mouse_move(answer.center(), None, Modifiers::default());
    cx.run_until_parked();
    advance(cx, 150);
    assert_eq!(cx.debug_bounds("chat-title-0").unwrap(), idle);

    let workspace = cx.debug_bounds("workspace-title-0").unwrap();
    assert!(workspace.right() <= px(144.), "{workspace:?}");
    cx.simulate_mouse_move(workspace.center(), None, Modifiers::default());
    cx.run_until_parked();
    advance(cx, 150);
    let compact = cx.debug_bounds("workspace-title-0").unwrap();
    assert_eq!(compact.left(), workspace.left());
    assert!(
        compact.right() < workspace.right(),
        "{workspace:?} {compact:?}"
    );
    cx.simulate_mouse_move(answer.center(), None, Modifiers::default());
    cx.run_until_parked();
    advance(cx, 150);
    assert_eq!(cx.debug_bounds("workspace-title-0").unwrap(), workspace);
    cx.update(|_, cx| {
        view.update(cx, |d, cx| {
            assert!(d.rename_chat(0, "   ").is_err());
            d.rename_chat(0, "  Workspace tour ").unwrap();
            d.chats[0].transcript = Transcript::default();
            d.chats[0].refresh(&d.store).unwrap();
            assert_eq!(d.chats[0].title, "Workspace tour");
            assert_eq!(d.chats[0].transcript.turns[0].prompt.as_str(), prompt);
            assert_eq!(
                d.store.engine().chat("chat").unwrap().attributes["title"],
                "Workspace tour"
            );
            cx.notify();
        })
    });
    cx.simulate_resize(size(px(1710.), px(900.)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("prompt-1-0").unwrap().size.height < bubble.size.height);
    assert!(cx.debug_bounds("reply-1-0").unwrap().size.height < answer.size.height);
}

#[gpui::test]
fn the_end_of_a_background_command_starts_its_idle_chat_once(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let script = Arc::new(support::Script::default());
    let command = r#"{"command":"until [ -e go ]; do sleep 0.05; done","run_in_background":true}"#;
    script.reply("r1", "", &[("c1", "Bash", command)]);
    script.reply("r2", "Waiting.", &[]);
    let root = dir.path().canonicalize().unwrap();
    let home = support::home(&root);
    let store = support::chats_with(&home);
    let binding = support::binding(&root);
    store.create("chat", &binding).unwrap();
    let run = support::run(&binding, &script, &Arc::default(), true);
    let input = Some(Prompt::new("first", "Run it"));
    store.drive("chat", run, input).unwrap();
    let start = Startup::load(home, ChatOptions::default(), Some("chat".into()), store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.update(|w, cx| view.update(cx, |d, cx| d.watch(w, cx)));
    // No provider opens in a test, so a started chat ends in an error.
    let started = |cx: &mut gpui::VisualTestContext| {
        cx.run_until_parked();
        view.read_with(cx, |d, _| d.chats[0].busy || d.chats[0].error.is_some())
    };
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(!started(cx));

    std::fs::write(root.join("go"), "").unwrap();
    let wait = |cx: &mut gpui::VisualTestContext, done: &dyn Fn(&Desktop) -> bool| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if view.read_with(cx, |d, _| done(d)) {
                return;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    wait(cx, &|d| d.chats[0].error.is_some() && !d.chats[0].busy);

    // The failed start is not repeated when the chat changes again.
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            d.chats[0].error = None;
            d.wake_changed(None, w, cx);
        });
    });
    assert!(!started(cx));
}

#[gpui::test]
fn background_reads_ignore_stale_titles_and_reload_evicted_tabs(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats();
    let binding = support::binding(dir.path());
    for i in 0..12 {
        let id = format!("chat-{i}");
        store.create(&id, &binding).unwrap();
        store
            .engine()
            .send(&id, "message", &format!("prompt-{i}"), Value::Null)
            .unwrap();
    }
    let Action::Chat { mut options, .. } = Cli::parse_from(["syzygy", "chat"]).command else {
        unreachable!()
    };
    options.workspace = dir.path().to_owned();
    let start = Startup::load(home, options, Some("chat-0".into()), store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.run_until_parked();
    let original = cx.update(|_, cx| view.read(cx).active);
    for index in 0..12 {
        if index == original {
            continue;
        }
        cx.update(|w, cx| view.update(cx, |d, cx| d.select(index, w, cx)));
        cx.run_until_parked();
    }
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            assert_eq!(d.chats[original].transcript.position, 0);
            assert_eq!(
                d.chats
                    .iter()
                    .filter(|c| c.transcript.position != 0)
                    .count(),
                9
            );
            d.select(original, w, cx);
            assert!(d.chats[original].loading());
            d.rename_chat(original, "Renamed while loading").unwrap();
        })
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let chat = &view.read(cx).chats[original];
        assert_eq!(chat.title, "Renamed while loading");
        assert_eq!(chat.transcript.turns[0].prompt, "prompt-0");
        assert!(!chat.loading());
    });
    // A long chat shows before the check that folds its whole log again.
    let index = cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            let evicted = |chat: &Chat| chat.transcript.position == 0;
            let index = d.chats.iter().position(evicted).unwrap();
            d.select(index, w, cx);
            d.set_input("typed early".into(), w, cx);
            index
        })
    });
    while cx.update(|_, cx| view.read(cx).chats[index].loading()) {
        assert!(cx.executor().tick());
    }
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            let chat = &d.chats[index];
            assert_eq!(chat.transcript.turns.len(), 1);
            assert!(chat.checking && !chat.can_send() && !chat.can_edit_settings());
            d.send(d.focused, w, cx);
            let input = d.tabs[&d.focused].input.read(cx).value();
            assert_eq!(input.as_ref(), "typed early");
            assert!(!d.chats[index].busy);
        })
    });
    cx.run_until_parked();
    cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            let chat = &d.chats[index];
            assert!(!chat.checking && chat.can_send() && chat.can_edit_settings());
            assert_eq!(chat.transcript.turns.len(), 1);
            d.set_input(String::new(), w, cx);
        })
    });
    // A tab can be removed before its first background load returns.
    let removed = cx.update(|w, cx| {
        view.update(cx, |d, cx| {
            let index = d
                .chats
                .iter()
                .position(|chat| chat.transcript.position == 0)
                .unwrap();
            d.select(index, w, cx);
            assert!(d.chats[index].loading());
            d.chats[index].removed = true;
            d.remove_orphans(w, cx);
            index
        })
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let chat = &view.read(cx).chats[removed];
        assert_eq!(chat.transcript.position, 0);
        assert!(!chat.loading());
    });
}
