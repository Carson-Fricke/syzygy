use super::Usage;
use runtime::{
    contracts::model::TokenUsage,
    engine::read::{RequestEnd, RequestOutcome, RequestStart},
};

fn start(invocation: &str, purpose: Option<&str>) -> RequestStart {
    RequestStart {
        contract: None,
        binding: serde_json::from_value(
            serde_json::json!({"provider":"test","account":"test","model_id":"test"}),
        )
        .unwrap(),
        invocation: invocation.into(),
        through: 0,
        snapshot: String::new(),
        profile: String::new(),
        purpose: purpose.map(Into::into),
        detail: None,
        audit: None,
    }
}

fn end(invocation: &str, input_tokens: Option<u64>) -> RequestEnd {
    RequestEnd {
        invocation: invocation.into(),
        outcome: RequestOutcome::Completed,
        reason: None,
        usage: Some(TokenUsage {
            input_tokens,
            output_tokens: Some(20),
            ..TokenUsage::default()
        }),
        reply: None,
        failure: None,
        evidence: None,
        retry_at: None,
        recovery: None,
        continuation: None,
        blocked: false,
        detail: None,
    }
}

#[test]
fn last_input_replaces_earlier_measurements_and_excludes_the_reply() {
    let mut usage = Usage {
        base: [512, 320],
        ..Default::default()
    };
    let initial = usage.breakdown(0);
    assert!(initial[0] > 0 && initial[1] > 0);
    assert_eq!(initial[2..], [0; 5]);
    usage.messages = 10;
    usage.begin(&start("first", None));
    usage.calls = 15;
    usage.finish(&end("first", Some(9000)));
    assert_eq!(usage.breakdown(0).iter().sum::<usize>(), 9015);
    usage.results = 103;
    usage.begin(&start("second", None));
    usage.messages += 88;
    usage.finish(&end("second", Some(9200)));
    let parts = usage.breakdown(13);
    assert_eq!(parts.iter().sum::<usize>(), 9200 + 88 + 13);
    assert_eq!(parts[2..5], [98, 15, 103]);
    assert_eq!(parts[6], 13);
    assert_eq!(usage.breakdown(0)[6], 0);
}

#[test]
fn smaller_provider_counts_fit_the_measured_prefix_only() {
    let mut usage = Usage {
        base: [512, 320],
        ..Default::default()
    };
    usage.begin(&start("one", None));
    usage.messages += 10;
    usage.finish(&end("one", Some(42)));
    assert_eq!(usage.breakdown(0).iter().sum::<usize>(), 52);
    usage.begin(&start("two", None));
    usage.finish(&end("two", None));
    usage.begin(&start("other", Some("summary")));
    usage.finish(&end("other", Some(999)));
    assert_eq!(usage.breakdown(5).iter().sum::<usize>(), 57);
}

#[cfg(feature = "desktop")]
#[test]
fn meter_formats_small_shares_and_zero_counts() {
    use crate::desktop::context_usage::percent;
    use crate::settings::number;
    assert_eq!(number(1_050_000), "1,050,000");
    assert_eq!(percent(0, 0), "—");
    assert_eq!(percent(0, 1000), "0%");
    assert_eq!(percent(1, 1000), "<1%");
    assert_eq!(percent(950, 1000), "95%");
}

#[cfg(feature = "desktop")]
#[test]
fn group_active_accounts_across_agents_and_settings_without_charging_history_twice() {
    use crate::chats::usage::{Participant, group};
    use runtime::engine::read::{Event, Fact, RequestUsage};
    let add = |ledger: &mut RequestUsage, position, fact| {
        ledger.apply(&Event {
            position,
            conversation: "chat".into(),
            id: format!("event-{position}"),
            fact,
        });
    };
    let request = |id: &str, key: &str, model: &str| {
        let mut s = start(id, None);
        s.binding.account = key.into();
        s.binding.model_id = model.into();
        Fact::RequestStarted(s)
    };
    let mut primary = RequestUsage::default();
    add(&mut primary, 1, request("one", "a", "first"));
    add(&mut primary, 2, request("two", "b", "second"));
    add(&mut primary, 3, Fact::RequestEnded(end("one", Some(900))));
    let mut reply = end("two", Some(12));
    reply.usage.as_mut().unwrap().cached_input_tokens = Some(7);
    reply.usage.as_mut().unwrap().reasoning_tokens = Some(3);
    add(&mut primary, 4, Fact::RequestEnded(reply.clone()));
    add(&mut primary, 4, Fact::RequestEnded(reply));
    let mut child = RequestUsage::default();
    add(&mut child, 1, request("one", "b", "third"));
    add(&mut child, 2, Fact::RequestEnded(end("one", Some(0))));
    let mut other = RequestUsage::default();
    add(&mut other, 1, request("one", "a", "first"));
    let actor = |role, usage, active| Participant {
        role,
        usage,
        active,
        fallback: None,
    };
    let accounted = group(&[
        actor("Primary", &primary, true),
        actor("Reviewer", &child, true),
        actor("Verifier", &other, true),
    ]);
    assert_eq!(accounted.len(), 2);
    assert_eq!(accounted[0].models, ["second", "third"]);
    assert_eq!(accounted[0].roles, ["Primary", "Reviewer"]);
    let t = &accounted[0].totals;
    assert_eq!(
        (t.requests, t.total.value, t.input.value, t.output.value),
        (2, 52, 12, 40)
    );
    assert_eq!(
        (t.cached.value, t.cached.reports, t.input.reports),
        (7, 1, 2)
    );
    assert_eq!(accounted[1].totals.input.value, 900);
    let closed = group(&[
        actor("Primary", &primary, true),
        actor("Reviewer", &child, false),
        actor("Verifier", &other, false),
    ]);
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].totals, *t);
}
