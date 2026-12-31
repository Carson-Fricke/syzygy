use serde_json::json;
use syzygy_codec_messages::{Format, Sources, prepare};
use syzygy_provider_projection::ToolNames;
use syzygy_runtime_contracts::model::{ModelItem, RequestOptions};

#[test]
fn the_adapter_supplies_model_defaults_and_replay_scope() {
    let compile = |provider, history: &[ModelItem]| {
        let mut options = RequestOptions::default();
        options.presentation.use_model_defaults = true;
        prepare(
            "model",
            Format {
                replay_provider: provider,
                tool_names: ToolNames::Namespaced,
                output_limit: 1234,
                default_reasoning: Some("medium".into()),
                billing_header: None,
            },
            history,
            &options,
            &Sources {
                connection: "same-account",
                files: None,
                until: 0,
                audit: false,
            },
        )
    };
    let mut history = vec![ModelItem::user("question")];
    let (catalog, body) = compile("first", &history).unwrap();
    assert_eq!(body["max_tokens"], 1234);
    assert_eq!(body["output_config"]["effort"], "medium");
    assert_eq!(compile("second", &history).unwrap().1, body);
    let reply = catalog
        .reply(json!({"id":"r","role":"assistant","stop_reason":"end_turn",
        "content":[{"type":"text","text":"ok"}]}))
        .unwrap();
    history.push(ModelItem::Assistant {
        reply,
        results: vec![],
    });
    history.push(ModelItem::user("follow-up"));
    assert!(compile("first", &history).is_ok());
    assert!(compile("second", &history).is_err());
}
