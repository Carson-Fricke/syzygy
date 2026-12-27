// IMPORTANT PRODUCTION CODE - do not modify without explicitly asking the user

use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use syzygy_runtime_contracts::model::ErrorKind;
use tempfile::tempdir;
use tiny_http::{Header, Response, Server};

use super::*;

const ACCESS: &str = "fixture-access";
const REFRESH: &str = "fixture-refresh";

fn paths(root: &Path) -> Paths {
    let config = root.join("claude");
    Paths {
        home: Some(root.join("syzygy")),
        config: Some(config.clone()),
        accounts: vec![config.join(".claude.json")],
        token: None,
    }
}

fn claude_login(config: &Path, access: &str, identity: Option<(&str, &str)>) {
    fs::create_dir_all(config).unwrap();
    let oauth = json!({
        "accessToken": access,
        "refreshToken": REFRESH,
        "expiresAt": now_ms() + 3_600_000,
        "scopes": ["user:inference", "user:profile"]
    });
    fs::write(
        config.join(".credentials.json"),
        serde_json::to_vec(&json!({
            "claudeAiOauth": oauth,
            "otherEntry": {"keep": true}
        }))
        .unwrap(),
    )
    .unwrap();
    if let Some((org, email)) = identity {
        fs::write(
            config.join(".claude.json"),
            serde_json::to_vec(&json!({
                "oauthAccount": {"organizationUuid": org, "emailAddress": email},
                "projects": {"/project": {"allowedTools": []}}
            }))
            .unwrap(),
        )
        .unwrap();
    }
}

#[test]
fn only_syzygy_owns_the_grant_and_signing_out_preserves_claude_code() {
    let dir = tempdir().unwrap();
    let paths = paths(dir.path());
    let config = paths.config.clone().unwrap();
    claude_login(&config, ACCESS, Some(("org-fixture", "Me@Example.com")));
    let credentials_path = config.join(".credentials.json");
    let settings_path = config.join(".claude.json");
    let credentials_before = fs::read(&credentials_path).unwrap();
    let settings_before = fs::read(&settings_path).unwrap();

    let scope = connect_with(&paths).unwrap();
    assert_eq!(scope, scope_from_account("org-fixture", "me@example.com"));
    assert_eq!(fs::read(&credentials_path).unwrap(), credentials_before);
    assert_eq!(fs::read(&settings_path).unwrap(), settings_before);

    let grant_path = paths.grant().unwrap();
    let (grant, stored_path) = load_grant(&paths).unwrap().unwrap();
    assert_eq!(stored_path, grant_path);
    assert_eq!(grant.access_token, ACCESS);
    assert_eq!(grant.refresh_token.as_deref(), Some(REFRESH));
    assert!(grant.expires_at > now_ms());
    assert_eq!(grant.scope, scope);
    #[cfg(windows)]
    assert!(!String::from_utf8_lossy(&fs::read(&grant_path).unwrap()).contains(ACCESS));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&grant_path).unwrap().permissions().mode() & 0o077,
            0
        );
    }
    assert_eq!(subscription_scope_with(&paths).unwrap(), scope);
    let subscription = Subscription::load_with(&paths, "http://127.0.0.1:0/token").unwrap();
    assert_eq!(subscription.scope(), scope);
    assert_eq!(subscription.bearer().unwrap(), ACCESS);

    // Syzygy keeps using its own grant after Claude Code's files change.
    fs::write(
        &credentials_path,
        serde_json::to_vec(&json!({
            "claudeAiOauth": {
                "accessToken": "changed-later",
                "refreshToken": "changed-refresh",
                "expiresAt": now_ms() + 3_600_000
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let subscription = Subscription::load_with(&paths, "http://127.0.0.1:0/token").unwrap();
    assert_eq!(subscription.bearer().unwrap(), ACCESS);
    assert_eq!(subscription_scope_with(&paths).unwrap(), scope);
    fs::write(&credentials_path, &credentials_before).unwrap();

    sign_out_with(&paths).unwrap();
    assert!(!grant_path.exists());
    assert_eq!(fs::read(&credentials_path).unwrap(), credentials_before);
    assert_eq!(fs::read(&settings_path).unwrap(), settings_before);
    assert_eq!(
        subscription_scope_with(&paths).unwrap_err().kind,
        ErrorKind::Auth
    );
    assert!(Subscription::load_with(&paths, "http://127.0.0.1:0/token").is_err());

    assert_eq!(connect_with(&paths).unwrap(), scope);
    assert_eq!(subscription_scope_with(&paths).unwrap(), scope);
}

#[test]
fn reconnecting_imports_a_new_claude_code_login_but_runtime_keeps_the_grant() {
    let dir = tempdir().unwrap();
    let paths = paths(dir.path());
    let config = paths.config.clone().unwrap();
    claude_login(&config, "token-a", Some(("org-a", "a@example.com")));
    let first = connect_with(&paths).unwrap();
    assert_eq!(first, scope_from_account("org-a", "a@example.com"));

    claude_login(&config, "token-b", Some(("org-b", "b@example.com")));
    assert_eq!(subscription_scope_with(&paths).unwrap(), first);
    let subscription = Subscription::load_with(&paths, "http://127.0.0.1:0/token").unwrap();
    assert_eq!(subscription.bearer().unwrap(), "token-a");

    let second = connect_with(&paths).unwrap();
    assert_ne!(second, first);
    assert_eq!(second, scope_from_account("org-b", "b@example.com"));
    assert_eq!(subscription_scope_with(&paths).unwrap(), second);
    let subscription = Subscription::load_with(&paths, "http://127.0.0.1:0/token").unwrap();
    assert_eq!(subscription.bearer().unwrap(), "token-b");
}

#[test]
fn environment_tokens_require_login_and_are_kept_in_the_grant() {
    let dir = tempdir().unwrap();
    let mut paths = paths(dir.path());
    paths.token = Some("fixture-env-token".into());
    assert_eq!(
        subscription_scope_with(&paths).unwrap_err().kind,
        ErrorKind::Auth
    );
    let scope = connect_with(&paths).unwrap();
    assert_eq!(scope, scope_from_token("fixture-env-token"));
    let grant = load_grant(&paths).unwrap().unwrap().0;
    assert_eq!(grant.access_token, "fixture-env-token");
    assert_eq!(grant.refresh_token, None);
    assert_eq!(grant.expires_at, 0);
    assert_eq!(grant.scope, scope);

    paths.token = None;
    assert_eq!(subscription_scope_with(&paths).unwrap(), scope);
    let subscription = Subscription::load_with(&paths, "http://127.0.0.1:0/token").unwrap();
    assert_eq!(subscription.bearer().unwrap(), "fixture-env-token");
    sign_out_with(&paths).unwrap();
    assert!(subscription_scope_with(&paths).is_err());
}

#[test]
fn the_built_in_sign_in_writes_only_syzygys_grant() {
    let dir = tempdir().unwrap();
    let paths = paths(dir.path());
    let config = paths.config.clone().unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let token_url = format!("http://{}/token", server.server_addr());
    let worker = std::thread::spawn(move || {
        let request = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let grant = json!({
            "access_token": "grant-access",
            "refresh_token": "grant-refresh",
            "expires_in": 3600,
            "account": {"uuid": "account-1", "email_address": "user@example.com"},
            "organization": {"uuid": "org-1"},
            "scope": "user:inference user:profile"
        });
        let response = Response::from_string(grant.to_string())
            .with_header(Header::from_bytes("Content-Type", "application/json").unwrap());
        request.respond(response).unwrap();
    });
    let state = Arc::new(Mutex::new(String::new()));
    let launch_state = state.clone();
    let code_state = state.clone();
    let scope = sign_in_with(
        &paths,
        &token_url,
        move |url| {
            *launch_state.lock().unwrap() = url
                .query_pairs()
                .find(|(name, _)| name == "state")
                .map(|(_, value)| value.into_owned())
                .unwrap();
            Ok(())
        },
        move || Ok(format!("grant-code#{}", code_state.lock().unwrap())),
    )
    .unwrap();
    worker.join().unwrap();

    assert_eq!(scope, scope_from_account("org-1", "user@example.com"));
    assert!(!config.join(".credentials.json").exists());
    assert!(!config.join(".claude.json").exists());
    let grant = load_grant(&paths).unwrap().unwrap().0;
    assert_eq!(grant.access_token, "grant-access");
    assert_eq!(grant.refresh_token.as_deref(), Some("grant-refresh"));
    assert!(grant.expires_at > now_ms());
    assert_eq!(grant.scope, scope);
    assert_eq!(subscription_scope_with(&paths).unwrap(), scope);
    let subscription = Subscription::load_with(&paths, &token_url).unwrap();
    assert_eq!(subscription.bearer().unwrap(), "grant-access");

    sign_out_with(&paths).unwrap();
    assert!(paths.grant().is_some_and(|path| !path.exists()));
    assert!(!config.join(".credentials.json").exists());
    assert!(subscription_scope_with(&paths).is_err());
}

#[test]
fn refresh_renews_only_syzygys_grant() {
    let dir = tempdir().unwrap();
    let paths = paths(dir.path());
    save_grant(
        &paths,
        &Grant {
            access_token: "stale-access".into(),
            refresh_token: Some("old-refresh".into()),
            expires_at: now_ms().saturating_sub(1_000),
            scope: "fixture-scope".into(),
        },
    )
    .unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let token_url = format!("http://{}/token", server.server_addr());
    let worker = std::thread::spawn(move || {
        let mut request = server
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let mut body = String::new();
        request.as_reader().read_to_string(&mut body).unwrap();
        let sent: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(sent["grant_type"], "refresh_token");
        assert_eq!(sent["refresh_token"], "old-refresh");
        assert!(sent.get("scope").is_none());
        let grant = json!({
            "access_token": "renewed-access",
            "refresh_token": "renewed-refresh",
            "expires_in": 3600
        });
        let response = Response::from_string(grant.to_string())
            .with_header(Header::from_bytes("Content-Type", "application/json").unwrap());
        request.respond(response).unwrap();
    });
    let subscription = Subscription::load_with(&paths, &token_url).unwrap();
    assert_eq!(subscription.bearer().unwrap(), "renewed-access");
    worker.join().unwrap();
    let grant = load_grant(&paths).unwrap().unwrap().0;
    assert_eq!(grant.access_token, "renewed-access");
    assert_eq!(grant.refresh_token.as_deref(), Some("renewed-refresh"));
    assert!(grant.expires_at > now_ms());
    assert_eq!(grant.scope, "fixture-scope");
    assert_eq!(subscription.bearer().unwrap(), "renewed-access");
    let config = paths.config.clone().unwrap();
    assert!(!config.join(".credentials.json").exists());
}

#[test]
fn account_scope_is_stable_across_token_rotation_and_email_case() {
    let first = scope_from_account("org", "Me@Example.com");
    let second = scope_from_account("org", " me@example.com ");
    assert_eq!(first, second);
    assert_ne!(first, scope_from_account("other", "me@example.com"));
    assert_ne!(first, scope_from_account("org", "other@example.com"));
    assert_ne!(first, scope_from_token("token"));
}

#[test]
fn pasted_codes_must_match_the_pending_state() {
    assert_eq!(parse_code("abc#state", "state").unwrap(), "abc");
    let error = parse_code("abc#other", "state").unwrap_err();
    assert_eq!(error.kind, ErrorKind::Auth);
    assert!(parse_code("abc", "state").is_err());
}
