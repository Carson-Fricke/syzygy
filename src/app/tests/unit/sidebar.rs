use super::{Kind, draft, load, sync_children, visible};
use crate::{Action, Cli, support};
use clap::Parser;
use runtime::contracts::session::{MessageContent, SessionMessage};
use runtime::engine::{Delivery, NewConversation, sources};
use serde_json::json;
use tempfile::tempdir;

#[test]
fn dragging_the_sidebar_can_collapse_reopen_and_leave_room_for_the_chat() {
    use super::resize::{COLLAPSED, MIN_WIDTH, ResizeSidebar, width};
    use gpui::px;
    let mut open = ResizeSidebar::new(px(280.), px(280.));
    let mut closed = ResizeSidebar::new(COLLAPSED, COLLAPSED);
    let viewport = px(1100.);
    assert_eq!(open.width(px(310.), viewport), px(310.));
    assert_eq!(open.width(px(100.), viewport), MIN_WIDTH);
    assert_eq!(open.width(px(40.), viewport), COLLAPSED);
    assert_eq!(closed.width(px(15.), viewport), COLLAPSED);
    assert_eq!(closed.width(px(40.), viewport), MIN_WIDTH);
    assert_eq!(closed.width(px(230.), viewport), px(230.));
    assert_eq!(open.width(px(500.), px(620.)), px(200.));
    assert_eq!(width(Some(COLLAPSED), px(620.)), COLLAPSED);
    assert_eq!(width(Some(px(310.)), px(620.)), px(200.));
    assert_eq!(width(Some(px(310.)), viewport), px(310.));
}

#[test]
fn drag_keeps_the_grab_offset_and_ignores_small_reversals_at_the_snap_point() {
    use super::resize::{COLLAPSED, MIN_WIDTH, ResizeSidebar};
    use gpui::px;
    let viewport = px(1100.);
    let mut drag = ResizeSidebar::new(px(280.), px(283.));
    assert_eq!(drag.width(px(283.), viewport), px(280.));
    assert_eq!(drag.width(px(284.), viewport), px(281.));
    assert_eq!(drag.width(px(82.), viewport), MIN_WIDTH);
    assert_eq!(drag.width(px(78.), viewport), COLLAPSED);
    assert_eq!(drag.width(px(85.), viewport), COLLAPSED);
    assert_eq!(drag.width(px(89.), viewport), MIN_WIDTH);
    let mut reopen = ResizeSidebar::new(COLLAPSED, COLLAPSED - px(3.));
    assert_eq!(reopen.width(px(23.), viewport), COLLAPSED);
    assert_eq!(reopen.width(px(26.), viewport), MIN_WIDTH);
    assert_eq!(reopen.width(px(20.), viewport), MIN_WIDTH);
}

#[test]
fn chats_group_by_full_path_and_keep_independent_drafts() {
    let home = tempdir().unwrap();
    let a = home.path().join("first/project");
    let b = home.path().join("second/project");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let store = support::chats();
    store.create("one", &support::binding(&a)).unwrap();
    store.create("two", &support::binding(&b)).unwrap();
    let (mut groups, mut chats, _) = load(&store, &b).unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].path, b);
    assert_eq!(visible(&chats, 0, &groups[0]), [(1, 0)]);
    assert_eq!(visible(&chats, 1, &groups[1]), [(0, 0)]);
    let Action::Chat { mut options, .. } = Cli::parse_from(["syzygy", "chat"]).command else {
        unreachable!()
    };
    options.workspace = b.clone();
    let first = draft(&mut chats, 0, options.clone());
    let original = chats[first].id.clone();
    options.workspace = a.clone();
    let second = draft(&mut chats, 1, options.clone());
    assert_ne!(first, second);
    assert_eq!(draft(&mut chats, 0, options), first);
    assert_eq!(chats[first].id, original);
    assert_ne!(chats[second].id, original);
    assert_eq!(chats[first].options.as_ref().unwrap().workspace, b);
    assert_eq!(chats[second].options.as_ref().unwrap().workspace, a);
    groups[0].collapsed = true;
    assert!(visible(&chats, 0, &groups[0]).is_empty());
}

#[test]
fn a_dragged_chat_takes_the_place_it_is_dropped_on_and_new_chats_arrive_on_top() {
    use super::{super::Chat, tree::place};
    let home = tempdir().unwrap();
    let (here, there) = (home.path().join("here"), home.path().join("there"));
    std::fs::create_dir_all(&here).unwrap();
    std::fs::create_dir_all(&there).unwrap();
    let store = support::chats();
    for id in ["one", "two", "three", "four"] {
        store.create(id, &support::binding(&here)).unwrap();
    }
    store
        .create("elsewhere", &support::binding(&there))
        .unwrap();
    let (groups, mut chats, _) = load(&store, &here).unwrap();
    let listed = |chats: &[Chat]| -> Vec<String> {
        let rows = visible(chats, 0, &groups[0]);
        rows.into_iter().map(|(i, _)| chats[i].id.clone()).collect()
    };
    assert_eq!(listed(&chats), ["four", "three", "two", "one"]);

    // Upwards the chat lands above its target, downwards below it.
    assert!(place(&mut chats, 0, 2));
    assert_eq!(listed(&chats), ["four", "one", "three", "two"]);
    assert!(place(&mut chats, 3, 2));
    assert_eq!(listed(&chats), ["one", "three", "four", "two"]);

    chats.push(Chat {
        id: "five".into(),
        ..Chat::default()
    });
    assert_eq!(listed(&chats), ["five", "one", "three", "four", "two"]);
    chats.push(Chat {
        id: "fork".into(),
        parent: Some(0),
        ..Chat::default()
    });
    // A chat stays in its workspace, and a fork under its source.
    for (moved, target) in [(1, 1), (4, 0), (0, 4), (6, 0), (0, 6)] {
        assert!(!place(&mut chats, moved, target), "{moved} onto {target}");
    }
    assert_eq!(listed(&chats), ["five", "one", "three", "four", "two"]);
    assert_eq!(visible(&chats, 1, &groups[1]), [(4, 0)]);
}

#[test]
fn agents_start_collapsed_and_show_their_assignment_on_selection() {
    let home = tempdir().unwrap();
    let store = support::chats();
    store
        .create("root", &support::binding(home.path()))
        .unwrap();
    for (id, parent) in [("helper", "root"), ("nested", "helper")] {
        let mut child = NewConversation::child(
            id,
            Kind::Agent,
            parent,
            json!(runtime::engine::Agent::new(
                id,
                runtime::engine::InputKind::Conversation
            )),
        );
        let content =
            MessageContent::new("Review this", sources::PARENT, None, None, vec![]).unwrap();
        child.messages.push(Delivery::new(
            SessionMessage::new(
                "assignment",
                runtime::contracts::MessageDirection::Incoming,
                std::sync::Arc::new(content),
                0,
            )
            .unwrap(),
            sources::PARENT,
        ));
        store.engine().create(child).unwrap();
    }
    let (mut groups, mut chats, _) = load(&store, home.path()).unwrap();
    assert_eq!(visible(&chats, 0, &groups[0]), [(0, 0)]);
    chats[0].expanded = true;
    assert_eq!(visible(&chats, 0, &groups[0]), [(0, 0), (1, 1)]);
    chats[1].expanded = true;
    sync_children(&store, &mut chats).unwrap();
    assert_eq!(visible(&chats, 0, &groups[0]), [(0, 0), (1, 1), (2, 2)]);
    groups[0].collapsed = true;
    assert!(visible(&chats, 0, &groups[0]).is_empty());
    groups[0].collapsed = false;
    assert_eq!(visible(&chats, 0, &groups[0]), [(0, 0), (1, 1), (2, 2)]);
    chats[0].expanded = false;
    assert_eq!(visible(&chats, 0, &groups[0]), [(0, 0)]);
    assert_eq!(chats[2].parent, Some(1));
    chats[2].refresh(&store).unwrap();
    assert_eq!(chats[2].title, "nested");
    assert_eq!(chats[2].transcript.turns[0].prompt, "Review this");
    assert!(!chats[2].resumable);
}

#[test]
fn enter_sends_and_shift_enter_edits_only_in_the_composer() {
    use super::super::{SendPrompt, shortcuts};
    use gpui::{KeyBinding, KeyContext, Keymap, Keystroke};
    use gpui_component::input::Enter;
    let newline = Enter { secondary: false };
    let mut keys = Keymap::new(vec![KeyBinding::new(
        "enter",
        newline.clone(),
        Some("Input"),
    )]);
    keys.add_bindings(shortcuts());
    let contexts = ["Syzygy", "Composer", "Input"].map(|name| KeyContext::try_from(name).unwrap());
    let first = |key: &str, context: &[KeyContext]| {
        keys.bindings_for_input(&[Keystroke::parse(key).unwrap()], context)
            .0[0]
            .clone()
    };
    assert!(first("enter", &contexts).action().partial_eq(&SendPrompt));
    assert!(
        first("shift-enter", &contexts)
            .action()
            .partial_eq(&newline)
    );
    // Other text, such as an agent's instructions, keeps its line breaks.
    let elsewhere = [contexts[0].clone(), contexts[2].clone()];
    assert!(first("enter", &elsewhere).action().partial_eq(&newline));
}

#[test]
fn history_skips_reselection_and_discards_forward_views_after_a_new_visit() {
    let mut history = super::super::History::default();
    history.visit(0, 1);
    history.visit(1, 2);
    assert_eq!(history.step(2, false), Some(1));
    history.visit(1, 1);
    assert_eq!(history.step(1, true), Some(2));
    assert_eq!(history.step(2, false), Some(1));
    history.visit(1, 3);
    assert_eq!(history.step(3, true), None);
    assert_eq!(history.step(3, false), Some(1));
    assert_eq!(history.step(1, false), Some(0));
    assert_eq!(history.step(0, false), None);
}
