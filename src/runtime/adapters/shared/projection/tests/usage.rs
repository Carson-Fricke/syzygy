//! Provider accounting describes one request. Detail counts are subsets.

use serde_json::json;
use syzygy_provider_projection::token_usage;
use syzygy_runtime_contracts::model::TokenUsage;

#[test]
fn normalized_counts_derive_the_total_only_from_input_and_output() {
    let usage = TokenUsage {
        input_tokens: Some(17),
        output_tokens: Some(5),
        cached_input_tokens: Some(7),
        cache_creation_input_tokens: Some(3),
        reasoning_tokens: Some(2),
        ..TokenUsage::default()
    };
    let expected = TokenUsage {
        total_tokens: Some(22),
        ..usage
    };
    assert_eq!(usage.normalized(), Some(expected));
    assert_eq!(expected.normalized(), Some(expected));
    assert_eq!(TokenUsage::default().normalized(), None);
}

#[test]
fn chat_and_responses_counts_include_cached_input_and_reasoning() {
    let expected = TokenUsage {
        input_tokens: Some(17),
        output_tokens: Some(5),
        cached_input_tokens: Some(7),
        reasoning_tokens: Some(2),
        total_tokens: Some(22),
        ..TokenUsage::default()
    };
    for usage in [
        json!({"input_tokens":17,"output_tokens":5,"cached_input_tokens":7,"reasoning_tokens":2}),
        json!({"input_tokens":17,"output_tokens":5,
            "input_tokens_details":{"cached_tokens":7},"output_tokens_details":{"reasoning_tokens":2}}),
        json!({"prompt_tokens":17,"completion_tokens":5,
            "prompt_tokens_details":{"cached_tokens":7},"completion_tokens_details":{"reasoning_tokens":2}}),
    ] {
        assert_eq!(token_usage(&usage), Some(expected));
    }
}

#[test]
fn only_claude_adds_cache_reads_and_writes_to_input() {
    let chat = json!({"prompt_tokens":17,"completion_tokens":5,
        "prompt_tokens_details":{"cached_tokens":7,"cache_write_tokens":3}});
    let claude = json!({"input_tokens":7,"cache_read_input_tokens":7,
        "cache_creation_input_tokens":3,"output_tokens":5});
    let expected = TokenUsage {
        input_tokens: Some(17),
        output_tokens: Some(5),
        cached_input_tokens: Some(7),
        cache_creation_input_tokens: Some(3),
        total_tokens: Some(22),
        ..TokenUsage::default()
    };
    assert_eq!(token_usage(&chat), Some(expected));
    assert_eq!(token_usage(&claude), Some(expected));
}

#[test]
fn missing_invalid_and_zero_counts_are_distinct() {
    for unknown in [
        json!(null),
        json!({}),
        json!({"input_tokens":-1,"output_tokens":"0"}),
    ] {
        assert_eq!(token_usage(&unknown), None);
    }
    let zero = token_usage(&json!({"completion_tokens":0})).unwrap();
    assert_eq!(zero.output_tokens, Some(0));
    assert_eq!(zero.input_tokens, None);
    assert_eq!(zero.total_tokens, None);
    let both = token_usage(&json!({"input_tokens":0,"output_tokens":0})).unwrap();
    assert_eq!(both.total_tokens, Some(0));
}

#[test]
fn reported_totals_take_precedence_and_derived_counts_never_wrap() {
    let explicit =
        token_usage(&json!({"input_tokens":11,"output_tokens":4,"total_tokens":42})).unwrap();
    assert_eq!(explicit.total_tokens, Some(42));
    let sum = token_usage(&json!({"prompt_tokens":u64::MAX,"completion_tokens":1})).unwrap();
    assert_eq!(sum.input_tokens, Some(u64::MAX));
    assert_eq!(sum.total_tokens, None);
    let cached =
        token_usage(&json!({"input_tokens":u64::MAX,"cache_read_input_tokens":1})).unwrap();
    assert_eq!(cached.input_tokens, None);
    assert_eq!(cached.cached_input_tokens, Some(1));
}
