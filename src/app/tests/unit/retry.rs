use super::*;
use crate::{
    ChatOptions,
    desktop::{Startup, workspace_tests::mount_desktop},
    support,
};
use core::prelude::v1::test;
use runtime::engine::read::{Event, Fact, Status};
use tempfile::tempdir;

fn scheduled(at: SystemTime) -> Status {
    Status::Retry {
        at,
        attempt: 1,
        position: 1,
        failure: Some(
            serde_json::json!({
                "kind":"provider_rejected", "status":429, "recoverable":true,
                "message":"Private provider details\nrequest id"
            })
            .into(),
        ),
    }
}

fn apply(chat: &mut Chat, status: Status) {
    let position = chat.transcript.position + 1;
    chat.transcript.apply(&Event {
        id: format!("status-{position}"),
        position,
        conversation: "chat".into(),
        fact: Fact::Status(status),
    });
}

#[test]
fn scheduled_retry_uses_the_deadline_even_on_status_only_replay() {
    let at = SystemTime::UNIX_EPOCH + Duration::from_millis(1_798_679_999_893);
    let mut chat = Chat {
        busy: true,
        ..Default::default()
    };
    apply(&mut chat, scheduled(at));
    let line = RetryLine::new(1, chat.retry().unwrap());
    let text = line.text(at - Duration::from_secs(7_784));
    let local = DateTime::<Local>::from(at + Duration::from_millis(107));
    assert!(
        text.starts_with("Rate limited · retry in 2h 10m ("),
        "{text}"
    );
    assert!(text.contains(&local.format("%-I:%M %p").to_string()));
    assert!(!text.contains("Private"));
    assert_eq!(
        line.text(at - Duration::from_millis(1500)),
        "Rate limited · retry in 2s · attempt 1"
    );
    assert_eq!(line.text(at), "Rate limited · retry due now · attempt 1");
    chat.stopping = true;
    assert!(chat.retry().is_none());
    chat.stopping = false;
    apply(&mut chat, Status::Running);
    assert!(chat.retry().is_none());
}

#[test]
fn tick_only_when_the_display_changes() {
    for (left, delay) in [
        (7_784_000, 44_000),
        (120_000, 60_000),
        (60_500, 500),
        (60_000, 1_000),
        (212, 212),
    ] {
        assert_eq!(
            next_tick(Duration::from_millis(left)),
            Duration::from_millis(delay)
        );
    }
}

#[gpui::test]
fn rate_limit_notice_is_a_single_line_and_stops_with_the_chat(cx: &mut gpui::TestAppContext) {
    let dir = tempdir().unwrap();
    let home = support::home(dir.path());
    let store = support::chats_with(&home);
    store.create("chat", &support::binding(dir.path())).unwrap();
    let start = Startup::load(home, ChatOptions::default(), Some("chat".into()), store).unwrap();
    let (view, cx) = mount_desktop(cx, start);
    cx.run_until_parked();
    cx.update(|_, cx| {
        view.update(cx, |d, cx| {
            let chat = &mut d.chats[d.active];
            chat.busy = true;
            apply(
                chat,
                scheduled(SystemTime::now() + Duration::from_secs(7784)),
            );
            cx.notify();
        })
    });
    cx.run_until_parked();
    assert_eq!(
        cx.debug_bounds("chat-retry-1").unwrap().size.height,
        px(16.)
    );
    cx.update(|_, cx| {
        view.update(cx, |d, cx| {
            let chat = &mut d.chats[d.active];
            chat.busy = false;
            assert!(chat.retry().is_none());
            cx.notify();
        })
    });
    cx.run_until_parked();
}
