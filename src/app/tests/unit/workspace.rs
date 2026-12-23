use super::*;
use crate::{Action, Cli, support};
use clap::Parser;
use core::prelude::v1::test;
use tempfile::tempdir;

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
    let view = view.unwrap();
    cx.simulate_resize(size(px(1480.), px(940.)));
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
    let grip = cx.debug_bounds("sash-[]").unwrap().center();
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
                std::fs::read_to_string(home.accounts.directory().join("desktop-layout.json"))
                    .unwrap();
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
    cx.simulate_keystrokes("enter");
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
                ["verify"]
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
            assert!(matches!(
                d.destination(d.focused),
                Destination::Parent(0, _)
            ));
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
