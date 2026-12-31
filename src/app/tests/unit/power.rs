use super::super::{worker::PendingApproval, workspace_tests::mount_desktop, *};
use super::{PBT_APMSUSPEND, notify, ptr, watch};
use crate::support;
use core::prelude::v1::test;
use runtime::engine::read::Fact;
use windows_sys::Win32::UI::WindowsAndMessaging::PBT_APMRESUMEAUTOMATIC;

#[gpui::test]
fn stop_before_a_draft_is_saved_keeps_the_prompt(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    let options = ChatOptions {
        workspace: dir.path().to_owned(),
        ..Default::default()
    };
    let start = Startup::load(home, options, None, store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.update(|window, cx| {
        view.update(cx, |desktop, cx| {
            let i = desktop.active;
            desktop.set_input("pending".into(), window, cx);
            desktop.chats[i].submitted = Some(desktop.take_submission(
                Destination::Chat(i),
                "id".into(),
                "pending".into(),
                window,
                cx,
            ));
            let chat = &mut desktop.chats[i];
            chat.busy = true;
            chat.starting = Some(worker::Start::default());
            let request = Request {
                chats: Arc::clone(&desktop.store),
                home: desktop.home.clone(),
                chat: chat.id.clone(),
                draft: Some((chat.options.clone().unwrap(), None)),
                prompt: Some(
                    desktop
                        .store
                        .input_filters()
                        .unwrap()
                        .prepare(Prompt::new("id", "pending"))
                        .unwrap(),
                ),
                starting: chat.starting.clone(),
            };
            desktop.stop(i, cx);
            let (tx, rx) = async_channel::unbounded();
            let result = request.run(&tx).unwrap();
            assert!(rx.is_empty());
            desktop.receive(i, Update::Finished(Ok(result)), window, cx);
            assert!(!desktop.chats[i].busy && desktop.chats[i].options.is_some());
            assert_eq!(
                desktop.tabs[&desktop.focused]
                    .input
                    .read(cx)
                    .value()
                    .as_ref(),
                "pending"
            );
        });
    });
}

#[gpui::test]
fn windows_suspend_stops_each_busy_chat_once_and_leaves_drafts_alone(
    cx: &mut gpui::TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    for id in ["visible", "background", "idle"] {
        store.create(id, &support::binding(dir.path())).unwrap();
    }
    let start = Startup::load(home, ChatOptions::default(), Some("visible".into()), store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    let (answer, reply) = mpsc::channel();
    cx.update(|window, cx| {
        view.update(cx, |desktop, cx| {
            watch(cx);
            desktop.set_input("draft".into(), window, cx);
            for chat in &mut desktop.chats {
                chat.busy = chat.id != "idle";
            }
            desktop.chats[desktop.active]
                .approvals
                .push_back(PendingApproval {
                    id: Uuid::new_v4(),
                    owner: "visible".into(),
                    kind: syzygy_local_tools::approve::ActionKind::Edit,
                    preview: "edit".into(),
                    answer,
                });
        });
    });
    // SAFETY: the registered callback takes no context or event payload.
    let send = |event| unsafe { notify(ptr::null(), event, ptr::null()) };
    send(PBT_APMRESUMEAUTOMATIC);
    cx.run_until_parked();
    assert!(cx.update(|_, cx| view.read(cx).chats.iter().all(|c| !c.stopping)));
    for event in [PBT_APMSUSPEND, PBT_APMSUSPEND, PBT_APMRESUMEAUTOMATIC] {
        send(event);
        cx.run_until_parked();
    }
    assert!(!reply.try_recv().unwrap());
    cx.update(|_, cx| {
        let desktop = view.read(cx);
        assert_eq!(desktop.chats.len(), 3);
        assert_eq!(
            desktop.tabs[&desktop.focused]
                .input
                .read(cx)
                .value()
                .as_ref(),
            "draft"
        );
        for chat in &desktop.chats {
            let busy = chat.id != "idle";
            assert_eq!(chat.stopping, busy);
            let controls = desktop
                .store
                .events(&chat.id, 0)
                .unwrap()
                .into_iter()
                .filter(|event| matches!(event.fact, Fact::Control(_)))
                .count();
            assert_eq!(controls, usize::from(busy));
        }
    });
}
