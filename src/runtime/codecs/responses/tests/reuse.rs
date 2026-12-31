use serde_json::json;
use syzygy_codec_responses::{Decoder, Format, Protocol, Step, native_output, render};
use syzygy_runtime_contracts::model::{Frame, ModelItem, RequestOptions};

#[test]
fn two_providers_share_the_codec_but_not_native_history() {
    let compile = |provider| {
        render(
            "model",
            "same-account",
            &[ModelItem::user("question")],
            &RequestOptions::default(),
            Format {
                replay_provider: provider,
                protocol: Protocol::Standard,
                parallel_tool_calls: true,
                reasoning_summary: None,
                prompt_cache_key: None,
                encrypted_reasoning: true,
                verbosity: None,
            },
        )
        .unwrap()
    };
    let (first, request) = compile("first");
    let (second, other) = compile("second");
    assert_eq!(request, other);
    let mut decoder = Decoder::new(first.clone(), false);
    let event = json!({"type":"response.completed","response":{
        "id":"r", "output":[{"type":"reasoning","encrypted_content":"opaque"}]
    }});
    let Step::Frame(Frame::Completed(reply)) = decoder.push(&event, &[]).unwrap() else {
        panic!("missing completion")
    };
    assert!(native_output(&first, &reply).is_ok());
    assert!(native_output(&second, &reply).is_err());
}
