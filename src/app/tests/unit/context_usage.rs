use super::{Usage, number, percent};
use runtime::{
    contracts::model::TokenUsage,
    engine::read::{RequestEnd, RequestOutcome, RequestStart},
};

fn start(invocation: &str, purpose: Option<&str>) -> RequestStart {
    RequestStart {
        assignment: None,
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

#[test]
fn meter_formats_small_shares_and_zero_counts() {
    assert_eq!(number(1_050_000), "1,050,000");
    assert_eq!(percent(0, 0), "—");
    assert_eq!(percent(0, 1000), "0%");
    assert_eq!(percent(1, 1000), "<1%");
    assert_eq!(percent(950, 1000), "95%");
}
