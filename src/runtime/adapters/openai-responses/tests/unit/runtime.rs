//! Drive a captured Codex exchange through the conversation engine and a
//! restart.

use super::*;
use crate::fixtures::{Host, research};
use serde_json::{Value, json};
use std::{
    sync::{Arc, atomic::AtomicUsize, atomic::Ordering},
    thread,
};
use syzygy_runtime_engine::{Engine, Error as EngineError, Settings as EngineSettings, Turned};
use syzygy_runtime_storage::{Log, MemoryLog, Metadata};
use tempfile::tempdir;
use tiny_http::{Header, Response, Server};

#[test]
fn a_restarted_host_continues_the_codex_exchange_from_the_log() {
    let fixture: Value = serde_json::from_str(include_str!("../codex_wire.json")).unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let mut client = ChatGpt::new().unwrap();
    client.api = format!("http://{}/v1", server.server_addr());
    let expected = fixture.clone();
    let worker =
        thread::spawn(move || {
            for index in 0..2 {
                let mut request = server
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap()
                    .unwrap();
                assert_eq!(request.url(), "/v1/responses");
                let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
                assert_eq!(body, expected["requests"][index]);
                let sse: String = expected["streams"][index]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|event| format!("data: {event}\n\n"))
                    .collect();
                request
                    .respond(Response::from_string(sse).with_header(
                        Header::from_bytes("Content-Type", "text/event-stream").unwrap(),
                    ))
                    .unwrap();
            }
        });
    let session: Session = serde_json::from_value(json!({
        "host":"d42b9d37-1907-43ef-8f50-7cb67eb0d00a", "client_id":"sample", "subject":"sample",
        "email":null,"id_token":"","access_token":"loopback","refresh_token":"",
        "scope":"chatgpt.tokens.use.direct", "expires_at":u64::MAX
    }))
    .unwrap();
    let options = RequestOptions {
        reasoning_effort: Some("medium".into()),
        ..Default::default()
    };
    let settings = Settings {
        parallel_tool_calls: true,
        reasoning_summary: Some("auto".into()),
        prompt_cache_key: None,
    };
    let home = tempdir().unwrap();
    let accounts = AccountStore::at(home.path().join("account")).unwrap();
    accounts.save(&session).unwrap();
    let provider: Arc<dyn Transport> =
        Arc::new(ResponsesProvider::new(client, accounts, "gpt-5.4", settings).unwrap());
    let runs = Arc::new(AtomicUsize::new(0));
    let log: Arc<dyn Log> = Arc::new(MemoryLog::default());

    // The first host runs the call, then stops before the follow-up request.
    let mut stopping = Host::new(
        Arc::clone(&provider),
        research(&fixture, &runs),
        options.clone(),
    );
    stopping.requests = Some(1);
    let first = Engine::new(
        Arc::clone(&log),
        "tests",
        Arc::new(stopping),
        EngineSettings::default(),
    )
    .unwrap();
    first
        .create_chat("chat", Metadata::new(), Default::default())
        .unwrap();
    first
        .send("chat", "turn", "Read the result for trial-7.", Value::Null)
        .unwrap();
    assert!(matches!(first.turn("chat"), Err(EngineError::Host(_))));
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    // A new host builds the follow-up request, with the reasoning and call it
    // replays natively, from the log alone.
    let host = Arc::new(Host::new(
        Arc::clone(&provider),
        research(&fixture, &runs),
        options,
    ));
    let restarted = Engine::new(log, "tests", host.clone(), EngineSettings::default()).unwrap();
    assert!(matches!(restarted.turn("chat").unwrap(), Turned::Ran(_)));
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the call never runs again");
    assert_eq!(json!(host.text()), fixture["text_deltas"]);
    worker.join().unwrap();
}
