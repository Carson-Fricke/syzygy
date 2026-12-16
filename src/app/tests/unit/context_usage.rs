use super::{Usage, number, percent};
use serde_json::json;

#[test]
fn last_input_replaces_earlier_measurements_and_excludes_the_reply() {
    let mut usage = Usage::default();
    let initial = usage.breakdown(0);
    assert!(initial[0] > 0 && initial[1] > 0);
    assert_eq!(initial[2..], [0; 5]);
    usage.messages = 10;
    usage.begin(&json!({"invocation":"first"}));
    usage.calls = 15;
    usage.finish(&json!({"invocation":"first","usage":{"input_tokens":9000,"cached_input_tokens":5000,"output_tokens":20}}));
    assert_eq!(usage.breakdown(0).iter().sum::<usize>(), 9015);
    usage.results = 103;
    usage.begin(&json!({"invocation":"second"}));
    usage.messages += 88;
    usage.finish(&json!({"invocation":"second","usage":{"input_tokens":9200}}));
    let parts = usage.breakdown(13);
    assert_eq!(parts.iter().sum::<usize>(), 9200 + 88 + 13);
    assert_eq!(parts[2..5], [98, 15, 103]);
    assert_eq!(parts[6], 13);
    assert_eq!(usage.breakdown(0)[6], 0);
}

#[test]
fn smaller_provider_counts_fit_the_measured_prefix_only() {
    let mut usage = Usage::default();
    usage.begin(&json!({"invocation":"one"}));
    usage.messages += 10;
    usage.finish(&json!({"invocation":"one","usage":{"input_tokens":42}}));
    assert_eq!(usage.breakdown(0).iter().sum::<usize>(), 52);
    usage.begin(&json!({"invocation":"two"}));
    usage.finish(&json!({"invocation":"two","usage":{"output_tokens":88}}));
    usage.begin(&json!({"invocation":"other","purpose":"summary"}));
    usage.finish(&json!({"invocation":"other","usage":{"input_tokens":999}}));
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
