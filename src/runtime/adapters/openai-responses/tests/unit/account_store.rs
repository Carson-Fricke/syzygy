//! A shared local grant rotates once and resumed history keeps only replay evidence.

use std::{
    fs,
    sync::{
        Arc, Barrier, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use serde_json::{Value, json};
use syzygy_runtime_contracts::OutputChannel;
use syzygy_runtime_engine::{Engine, Settings as EngineSettings, Turned, Window};
use syzygy_runtime_storage::{MemoryLog, Metadata};
use tempfile::tempdir;
use tiny_http::Server;

use super::*;
use crate::fixtures::*;

#[test]
fn saved_grant_rotates_once_and_resumed_history_contains_only_replay_evidence() {
    let directory = tempdir().unwrap();
    let home = directory.path().join("profile");
    let account = AccountStore::at(&home).unwrap();
    // A stale Codex link must neither block the public grant nor be replaced by it.
    let link = home.join("codex.link");
    fs::write(&link, b"unreadable link").unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let client = local_client(&server);
    let provider_client = local_client(&server);
    let fixture: Value = serde_json::from_str(include_str!("../codex_wire.json")).unwrap();
    let invoked = Arc::new(AtomicUsize::new(0));
    let tools = research(&fixture, &invoked);
    let browser = Arc::new(Mutex::new(None));
    let state = browser.clone();
    let issuer = client.oauth.issuer.clone();
    let worker = thread::spawn(move || {
        grant(&server, &state, &issuer, "code", false);
        grant(&server, &state, &issuer, "refresh", false);
        for i in [0, 1] {
            let mut request = next(&server, "POST", "/v1/responses");
            expect_bearer(&mut request, "fixture-access-renewed");
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            let json: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(json["input"], fixture["requests"][i]["input"]);
            reply_sse(request, fixture["streams"][i].as_array().unwrap());
        }
    });
    account
        .sign_in(&client, |url| {
            callback(url, &browser, false, CLIENT, 200);
            Ok(())
        })
        .unwrap();

    // Two independently opened host stores both observe the short-lived grant.
    // Only the first lock holder should call the token endpoint.
    let barrier = Barrier::new(2);
    let sessions = thread::scope(|scope| {
        let workers: Vec<_> = (0..2)
            .map(|_| {
                scope.spawn(|| {
                    let reopened = AccountStore::at(&home).unwrap();
                    barrier.wait();
                    reopened.session(&client).unwrap()
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(sessions[0].replay_scope(), sessions[1].replay_scope());
    assert!(!sessions[0].needs_refresh());
    let grant_path = home.join("account.grant");
    #[cfg(windows)]
    assert!(!String::from_utf8_lossy(&fs::read(&grant_path).unwrap()).contains("fixture-access"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&grant_path).unwrap().permissions().mode() & 0o077,
            0
        );
    }

    let provider = ResponsesProvider::new(
        provider_client,
        AccountStore::at(&home).unwrap(),
        "gpt-5.4",
        Settings::default(),
    )
    .unwrap();
    let host = Arc::new(Host::new(
        Arc::new(provider),
        tools,
        RequestOptions::default(),
    ));
    let engine = Engine::new(
        Arc::new(MemoryLog::default()),
        "tests",
        host.clone(),
        EngineSettings::default(),
    )
    .unwrap();
    let binding = json!({"connection":sessions[0].replay_scope(),"model":"gpt-5.4"});
    let Value::Object(binding) = binding else {
        unreachable!()
    };
    engine
        .create_chat("chat", Metadata::new(), binding)
        .unwrap();
    engine
        .send("chat", "turn", "Read the result for trial-7.", Value::Null)
        .unwrap();
    assert!(matches!(engine.turn("chat").unwrap(), Turned::Ran(_)));
    let text: String = host
        .deltas
        .lock()
        .unwrap()
        .iter()
        .filter(|delta| delta.channel == OutputChannel::Text)
        .map(|delta| delta.text.clone())
        .collect();
    assert_eq!(invoked.load(Ordering::SeqCst), 1);
    assert_eq!(text, "Trial seven passed.");
    worker.join().unwrap();

    account.forget().unwrap();
    assert!(!grant_path.exists());
    assert_eq!(fs::read(&link).unwrap(), b"unreadable link");
    assert!(AccountStore::at(&home).unwrap().session(&client).is_err());
    let entries = engine.entries("chat", Window::default()).unwrap();
    let stored =
        serde_json::to_string(&entries.iter().map(|entry| &entry.body).collect::<Vec<_>>())
            .unwrap();
    assert!(stored.contains("Trial seven passed."));
    for credential in [
        "fixture-access",
        "fixture-refresh",
        "fixture@example.invalid",
        CALLBACK_CODE,
    ] {
        assert!(!stored.contains(credential));
    }
}
