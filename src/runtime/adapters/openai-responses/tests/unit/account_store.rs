//! A shared local grant rotates once and resumed history keeps only replay evidence.

use std::{
    fs,
    sync::{Arc, Barrier, Mutex},
    thread,
};

use serde_json::{Value, json};
use syzygy_conversation::{Log, MemoryLog, RunOutcome, Timeline, WORKSPACE};
use syzygy_runtime_contracts::{
    OutputChannel,
    model::{ToolCall, ToolOutput},
};
use syzygy_runtime_storage::Query;
use tempfile::tempdir;
use tiny_http::Server;

use super::*;
use crate::fixtures::*;

#[test]
fn saved_grant_rotates_once_and_resumed_history_contains_only_replay_evidence() {
    let directory = tempdir().unwrap();
    let home = directory.path().join("profile");
    let account = AccountStore::at(&home).unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let client = local_client(&server);
    let provider_client = local_client(&server);
    let fixture: Value = serde_json::from_str(include_str!("../codex_wire.json")).unwrap();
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

    let log = MemoryLog::default();
    let mut timeline = Timeline::new(&log);
    timeline
        .bind(
            "chat",
            &json!({"connection":sessions[0].replay_scope(),"model":"gpt-5.4"}),
        )
        .unwrap();
    timeline
        .start("chat", "turn", "Read the result for trial-7.")
        .unwrap();
    let provider = ResponsesProvider::new(
        provider_client,
        AccountStore::at(&home).unwrap(),
        "gpt-5.4",
        Settings::default(),
    )
    .unwrap();
    let mut invoked = 0;
    let mut host = Host::new(|call: &ToolCall| {
        invoked += 1;
        assert_eq!(call.name, "read_trial");
        Ok(ToolOutput::Text(r#"{"passed":true}"#.into()))
    });
    let outcome = timeline
        .run("chat", &provider, &RequestOptions::default(), &mut host)
        .unwrap();
    let text: String = host
        .deltas
        .iter()
        .filter(|delta| delta.channel == OutputChannel::Text)
        .map(|delta| delta.text.as_str())
        .collect();
    drop(host);
    assert_eq!(outcome, RunOutcome::Complete);
    assert_eq!(invoked, 1);
    assert_eq!(text, "Trial seven passed.");
    worker.join().unwrap();

    account.forget().unwrap();
    assert!(!grant_path.exists());
    assert!(AccountStore::at(&home).unwrap().session(&client).is_err());
    let entries = log.read(&Query::conversation(WORKSPACE, "chat")).unwrap();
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
