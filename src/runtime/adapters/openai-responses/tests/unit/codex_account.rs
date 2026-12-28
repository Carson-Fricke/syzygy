use super::*;
use crate::fixtures::{expect_bearer, loopback_client, next, reply_json, reply_sse};
use crate::{AccountStore, Backend, ChatGpt, ModelItem, RequestOptions, Settings, wire};
use tempfile::tempdir;
use tiny_http::Server;

fn snapshot(user: &str, workspace: &str) -> Value {
    json!({
        "account":{"type":"chatgpt"},
        "userId":user,
        "workspaceRouting":{"chatgptAccountId":workspace,"backendOrigin":"https://chatgpt.com"}
    })
}

#[test]
#[ignore = "compiles and launches a local mock stdio server"]
fn perf_probe_account_service() {
    use std::{fs, time::Instant};
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("store");
    let accounts = AccountStore::at(&dir).unwrap();
    let executable = dir.join(format!("mock-account{}", env::consts::EXE_SUFFIX));
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock_account_server.rs");
    assert!(
        Command::new("rustc")
            .current_dir(&dir)
            .arg("--edition=2024")
            .arg(source)
            .arg("-o")
            .arg(&executable)
            .status()
            .unwrap()
            .success()
    );
    let client = ChatGpt::for_backend(Backend::Codex).unwrap();
    let mut link = Link {
        scope: access().scope,
        executable,
        home: dir.clone(),
    };
    accounts.save_link(&link).unwrap();
    fs::write(dir.join("mock.lock"), "").unwrap();
    fs::write(dir.join("launches"), "").unwrap();
    fs::write(dir.join("init.json"), json!({"codexHome":dir}).to_string()).unwrap();
    let identity = dir.join("account.json");
    fs::write(&identity, snapshot("user", "workspace").to_string()).unwrap();
    let mut samples = Vec::new();
    for _ in 0..20 {
        let start = Instant::now();
        assert_eq!(accounts.access(&client).unwrap().token, "mock-token");
        samples.push(start.elapsed());
    }
    samples.sort();
    let launches = fs::metadata(dir.join("launches")).unwrap().len();
    println!(
        "20 mock account grants: {launches} process launches, median {:?}",
        samples[10]
    );

    // The fixture holds an exclusive lock for its entire lifetime.
    let assert_stopped = || {
        fs::OpenOptions::new()
            .write(true)
            .open(dir.join("mock.lock"))
            .unwrap()
            .try_lock()
            .unwrap();
    };
    let changed = snapshot("other-user", "workspace");
    fs::write(identity, changed.to_string()).unwrap();
    assert!(accounts.access(&client).is_err());
    assert_stopped();
    link.scope = account(&changed).unwrap().0;
    accounts.save_link(&link).unwrap();
    assert_eq!(accounts.access(&client).unwrap().scope, link.scope);
    accounts.disconnect_codex().unwrap();
    assert_stopped();
    accounts.save_link(&link).unwrap();
    assert_eq!(accounts.access(&client).unwrap().scope, link.scope);
    drop(accounts);
    assert_stopped();
}

fn transcript(before: Value, after: Value, method: &str) -> Vec<u8> {
    let home = env::temp_dir();
    let messages = [
        json!({"id":1,"result":{"codexHome":home}}),
        json!({"method":"account/updated","params":{}}),
        json!({"id":2,"result":before}),
        json!({"id":3,"result":{"authMethod":method,"authToken":"test-access"}}),
        json!({"id":4,"result":after}),
    ];
    messages
        .into_iter()
        .map(|message| format!("{message}\n"))
        .collect::<String>()
        .into_bytes()
}

fn access() -> Access {
    let account = snapshot("user", "workspace");
    let mut requests = vec![];
    let (_, access) = Protocol::new(
        &mut requests,
        transcript(account.clone(), account, "chatgpt").as_slice(),
    )
    .access()
    .unwrap();
    let calls = String::from_utf8(requests).unwrap();
    assert!(!calls.contains("test-access"));
    let methods: Vec<_> = calls
        .lines()
        .map(|s| serde_json::from_str::<Value>(s).unwrap()["method"].clone())
        .collect();
    assert_eq!(
        methods,
        vec![
            "initialize",
            "initialized",
            "account/read",
            "getAuthStatus",
            "account/read"
        ]
    );
    access
}

#[test]
fn codex_sign_in_is_checked_before_and_after_reading_a_grant() {
    let first = snapshot("u1", "w1");
    let mut elsewhere = first.clone();
    elsewhere["workspaceRouting"]["backendOrigin"] = json!("https://elsewhere.invalid");
    for (other, method) in [
        (snapshot("u2", "w1"), "chatgpt"),
        (snapshot("u1", "w2"), "chatgpt"),
        (first.clone(), "apiKey"),
        (elsewhere, "chatgpt"),
        (Value::Null, "chatgpt"),
    ] {
        let result = Protocol::new(
            Vec::new(),
            transcript(first.clone(), other, method).as_slice(),
        )
        .access();
        assert!(result.is_err());
    }
    let link = Link {
        scope: "other".into(),
        home: env::temp_dir(),
        executable: env::current_exe().unwrap(),
    };
    assert!(link.validate(access()).is_err());
}

#[test]
fn only_connection_metadata_is_retained_and_unlinking_preserves_the_separate_login() {
    let home = tempdir().unwrap();
    let accounts = AccountStore::at(home.path().join("account")).unwrap();
    let saved = crate::fixtures::fixture_session();
    accounts.save(&saved).unwrap();
    let link = Link {
        scope: access().scope,
        executable: env::current_exe().unwrap(),
        home: env::temp_dir(),
    };
    let data = serde_json::to_string(&link).unwrap();
    assert!(!data.contains("test-access"));
    accounts.save_link(&link).unwrap();
    assert_eq!(accounts.scope_for(Backend::Codex).unwrap(), link.scope);
    assert_eq!(accounts.replay_scope().unwrap(), saved.replay_scope());
    assert_ne!(saved.replay_scope(), link.scope);
    let native = ChatGpt::for_backend(Backend::Codex).unwrap();
    let public = ChatGpt::new().unwrap();
    accounts.disconnect_codex().unwrap();
    assert_eq!(accounts.replay_scope().unwrap(), saved.replay_scope());
    assert!(accounts.access(&native).is_err());
    assert!(accounts.scope_for(Backend::Codex).is_err());

    accounts.save_link(&link).unwrap();
    accounts.forget().unwrap();
    assert!(accounts.replay_scope().is_err());
    assert!(accounts.access(&public).is_err());
    assert_eq!(accounts.scope_for(Backend::Codex).unwrap(), link.scope);
}

#[test]
fn credentials_cannot_cross_responses_backends() {
    let registered = Access {
        scope: "public".into(),
        token: "test-access".into(),
        workspace: None,
    };
    assert!(registered.headers(Backend::Codex).is_err());
    assert!(access().headers(Backend::ChatGpt).is_err());
}

#[test]
fn model_list_and_inference_use_the_same_native_workspace() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let client = loopback_client(server.server_addr(), Backend::Codex);
    let worker = std::thread::spawn(move || {
        for (method, path) in [
            (
                "GET",
                "/backend-api/codex/models?client_version=0.180.0-alpha.5",
            ),
            ("POST", "/backend-api/codex/responses"),
        ] {
            let mut req = next(&server, method, path);
            expect_bearer(&mut req, "test-access");
            let workspace = req
                .headers()
                .iter()
                .find(|h| h.field.equiv("chatgpt-account-id"))
                .unwrap();
            assert_eq!(workspace.value.as_str(), "workspace");
            if method == "GET" {
                reply_json(
                    req,
                    &json!({"models":[{"slug":"gpt-6.3-astra","visibility":"list"}]}),
                );
            } else {
                let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
                assert!(!body.to_string().contains("test-access"));
                reply_sse(
                    req,
                    &[
                        json!({"type":"response.created","response":{"id":"resp_fixture"}}),
                        json!({"type":"response.completed","response":{"id":"resp_fixture","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"OK"}]}]}}),
                    ],
                );
            }
        }
    });
    let grant = access();
    let models = client.models_for(&grant).unwrap();
    let model = &models[0].id;
    let (binding, payload) = wire::prepare(
        model,
        &grant.scope,
        &[ModelItem::user("Test")],
        &RequestOptions::default(),
        &Settings::codex(model),
    )
    .unwrap();
    let response = client.post(&grant, payload, None).unwrap();
    let frames = ChatGpt::decode(response, binding).unwrap();
    assert_eq!(crate::fixtures::drain(frames).1.unwrap().text, "OK");
    worker.join().unwrap();
}

#[test]
fn account_service_serializes_concurrent_reads_and_recovers_after_eof() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let services = Services::default();
    let link = Link {
        scope: access().scope,
        home: env::temp_dir(),
        executable: env::current_exe().unwrap(),
    };
    let launches = AtomicUsize::new(0);
    let launch = || {
        launches.fetch_add(1, Ordering::SeqCst);
        let account = snapshot("user", "workspace");
        let mut output = format!("{}\n", json!({"id":1,"result":{"codexHome":link.home}}));
        for i in 0..4 {
            let first = 2 + 3 * i;
            for message in [
                json!({"id":first,"result":account}),
                json!({"id":first+1,"result":{"authMethod":"chatgpt","authToken":format!("mock-{i}")}}),
                json!({"id":first+2,"result":account}),
            ] {
                output += &format!("{message}\n");
            }
        }
        super::Server::start(None, std::io::sink(), std::io::Cursor::new(output))
    };
    let read = || services.using(&link, launch).map(|grant| grant.token);
    std::thread::scope(|scope| {
        let readers: Vec<_> = (0..4).map(|_| scope.spawn(read)).collect();
        let mut tokens: Vec<_> = readers
            .into_iter()
            .map(|reader| reader.join().unwrap().unwrap())
            .collect();
        tokens.sort();
        assert_eq!(tokens, ["mock-0", "mock-1", "mock-2", "mock-3"]);
    });
    assert_eq!(launches.load(Ordering::SeqCst), 1);
    assert!(read().is_err());
    assert_eq!(read().unwrap(), "mock-0");
    assert_eq!(launches.load(Ordering::SeqCst), 2);
    let changed = Link {
        scope: "another-user".into(),
        ..link.clone()
    };
    assert!(services.using(&changed, launch).is_err());
    assert_eq!(launches.load(Ordering::SeqCst), 3);
    services.reset();
    assert_eq!(read().unwrap(), "mock-0");
}

#[test]
fn reopened_chats_share_bounded_clients_only_for_the_same_binding() {
    use crate::ResponsesProvider;
    use std::sync::Arc;
    let directory = tempdir().unwrap();
    let accounts = AccountStore::at(directory.path().join("account")).unwrap();
    let mut link = Link {
        scope: access().scope,
        home: env::temp_dir(),
        executable: env::current_exe().unwrap(),
    };
    accounts.save_link(&link).unwrap();
    let open = |model: &str, chat: &str| {
        ResponsesProvider::for_chat(accounts.clone(), Backend::Codex, model, chat)
            .unwrap()
            .client
    };
    let client = open("gpt-5", "main");
    assert!(Arc::ptr_eq(&client, &open("gpt-5", "main")));
    assert!(!Arc::ptr_eq(&client, &open("gpt-5", "child")));
    assert!(!Arc::ptr_eq(&client, &open("gpt-5.1", "main")));
    for i in 0..8 {
        open("gpt-5", &format!("other-{i}"));
    }
    let reopened = open("gpt-5", "main");
    assert!(!Arc::ptr_eq(&client, &reopened));
    link.scope = "another-account".into();
    accounts.save_link(&link).unwrap();
    assert!(!Arc::ptr_eq(&reopened, &open("gpt-5", "main")));
    accounts.disconnect_codex().unwrap();
    assert!(ResponsesProvider::for_chat(accounts, Backend::Codex, "gpt-5", "main").is_err());
}

#[test]
fn a_changed_cli_sign_in_replaces_the_account_process() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let home = tempdir().unwrap();
    let services = Services::default();
    let link = Link {
        scope: access().scope,
        home: home.path().into(),
        executable: env::current_exe().unwrap(),
    };
    let launches = AtomicUsize::new(0);
    // Like the CLI, each process keeps answering for the account it loaded.
    let launch = || {
        let user = ["user", "user", "someone-else"][launches.fetch_add(1, Ordering::SeqCst)];
        let account = snapshot(user, "workspace");
        let mut output = format!(
            "{}
",
            json!({"id":1,"result":{"codexHome":link.home}})
        );
        for i in 0..4 {
            let first = 2 + 3 * i;
            for message in [
                json!({"id":first,"result":account}),
                json!({"id":first+1,"result":{"authMethod":"chatgpt","authToken":"mock"}}),
                json!({"id":first+2,"result":account}),
            ] {
                output += &format!(
                    "{message}
"
                );
            }
        }
        super::Server::start(None, std::io::sink(), std::io::Cursor::new(output))
    };
    let read = || services.using(&link, launch);
    let sign_in = home.path().join("auth.json");
    read().unwrap();
    read().unwrap();
    assert_eq!(launches.load(Ordering::SeqCst), 1);
    std::fs::write(&sign_in, "first").unwrap();
    read().unwrap();
    read().unwrap();
    assert_eq!(launches.load(Ordering::SeqCst), 2);
    std::fs::write(&sign_in, "another account").unwrap();
    assert!(read().is_err());
    assert_eq!(launches.load(Ordering::SeqCst), 3);
}
