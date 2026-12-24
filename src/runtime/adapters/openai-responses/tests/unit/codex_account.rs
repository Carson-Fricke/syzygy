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
    let (_, access) = exchange(
        &mut requests,
        transcript(account.clone(), account, "chatgpt").as_slice(),
    )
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
        let result = exchange(
            Vec::new(),
            transcript(first.clone(), other, method).as_slice(),
        );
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
