use std::collections::HashSet;

use syzygy_worker_execution::{Candidate, ReadyQueue};

fn work<'a>(
    key: &'a str,
    resource: &'a str,
    created_at: &str,
    payload: &'static str,
) -> Candidate<&'a str, &'a str, &'static str> {
    Candidate {
        key,
        resource,
        created_at: created_at.into(),
        tie_breaker: key.into(),
        payload,
    }
}

#[test]
fn repeated_notifications_keep_contention_delays_and_free_slots_run_in_order() {
    let mut queue = ReadyQueue::default();
    queue.retry(work("001", "chat-a", "01", "retry"), 10.0);
    queue.observe(work("001", "chat-a", "01", "refreshed retry"));
    queue.observe(work("004", "chat-b", "03", "later"));
    queue.observe(work("002", "chat-a", "02", "busy"));
    queue.observe(work("003", "chat-b", "02", "oldest ready"));
    let active = HashSet::from(["chat-a"]);

    let ready = queue.take_ready(9.0, active, 3);
    assert_eq!(ready, [("chat-b", "oldest ready")]);
    assert_eq!(queue.take_ready(9.0, HashSet::new(), 1)[0].1, "busy");
    assert_eq!(
        queue.take_ready(10.0, HashSet::new(), 1)[0].1,
        "refreshed retry"
    );
    assert_eq!(queue.take_ready(10.0, HashSet::new(), 1)[0].1, "later");
    assert!(queue.is_empty());
}

#[test]
fn independent_scopes_can_reuse_local_keys_and_dispatch_in_host_order() {
    let mut queue = ReadyQueue::default();
    for (scope, key) in [("a", "2"), ("z", "1"), ("b", "2")] {
        queue.observe(Candidate {
            key: (scope, key),
            resource: (scope, "chat"),
            created_at: "now".into(),
            tie_breaker: key.into(),
            payload: scope,
        });
    }
    assert_eq!(
        queue.take_ready(0.0, HashSet::new(), 3),
        [
            (("z", "chat"), "z"),
            (("a", "chat"), "a"),
            (("b", "chat"), "b")
        ]
    );
}
