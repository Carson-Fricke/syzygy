use serde_json::json;
use syzygy_codec_chat_completions::{Format, prepare};
use syzygy_provider_projection::{StreamCompletion, ToolNames};
use syzygy_runtime_contracts::model::{Dialect, ModelItem, RequestOptions};

#[test]
fn a_shared_dialect_does_not_share_replay() {
    let compile = |provider, history: &[ModelItem]| {
        prepare(
            "model",
            "same-account",
            Format {
                dialect: Dialect::Plain,
                tool_names: ToolNames::Namespaced,
                upstream: None,
                replay_provider: provider,
            },
            history,
            &RequestOptions::default(),
        )
    };
    let mut history = vec![ModelItem::user("question")];
    let (catalog, body) = compile("first", &history).unwrap();
    assert_eq!(compile("second", &history).unwrap().1, body);
    let reply = catalog
        .reply(StreamCompletion {
            body: json!({"id":"r","choices":[{"finish_reason":"stop","message":{
            "role":"assistant","content":"ok","tool_calls":[]}}]}),
            display_reasoning: String::new(),
        })
        .unwrap();
    history.push(ModelItem::Assistant {
        reply,
        results: vec![],
    });
    history.push(ModelItem::user("follow-up"));
    assert!(compile("first", &history).is_ok());
    assert!(compile("second", &history).is_err());
}
