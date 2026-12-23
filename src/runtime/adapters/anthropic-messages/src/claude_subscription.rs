use std::{
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Url};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use syzygy_provider_http::deliver;
use syzygy_runtime_contracts::model::ProviderError;

pub(crate) const REQUEST_VERSION: &str = "2023-06-01";
pub(crate) const BETAS: &str = "claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14,context-management-2025-06-27,thinking-token-count-2026-05-13,effort-2025-11-24,thinking-display-updates-2026-08-18,extended-cache-ttl-2025-04-11";
pub(crate) const USER_AGENT: &str = "claude-cli/2.1.347 (external, cli)";

const LABEL: &str = "Claude Code";
const OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const OAUTH_AUTHORIZE: &str = "https://claude.ai/oauth/authorize";
const OAUTH_TOKEN: &str = "https://console.anthropic.com/v1/oauth/token";
const OAUTH_REDIRECT: &str = "https://console.anthropic.com/oauth/code/callback";
const OAUTH_SCOPE: &str = "org:create_api_key user:profile user:inference";

fn not_signed_in() -> ProviderError {
    ProviderError::auth(
        "Claude Code subscription is not signed in; run `claude auth login` (install the Claude \
         Code executable and put `claude` on PATH), sign in with `syzygy login --provider \
         claude-subscription`, or set CLAUDE_CODE_OAUTH_TOKEN",
    )
}

fn expired() -> ProviderError {
    ProviderError::auth(
        "Claude Code subscription sign-in expired; run `claude auth login` or sign in again with \
         `syzygy login --provider claude-subscription`",
    )
}

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

fn home_dir() -> Option<PathBuf> {
    env::home_dir()
}

fn explicit_config_dir() -> Option<PathBuf> {
    env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn config_dir() -> Option<PathBuf> {
    explicit_config_dir().or_else(|| home_dir().map(|home| home.join(".claude")))
}

fn credentials_path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join(".credentials.json"))
}

fn account_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(dir) = explicit_config_dir() {
        paths.push(dir.join(".claude.json"));
    }
    if let Some(home) = home_dir() {
        paths.push(home.join(".claude.json"));
    }
    if explicit_config_dir().is_none()
        && let Some(dir) = config_dir()
    {
        paths.push(dir.join(".claude.json"));
    }
    paths.dedup();
    paths
}

fn string<'a>(value: &'a Value, names: &[&str]) -> Option<&'a str> {
    names.iter().find_map(|name| {
        value
            .get(*name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    })
}

fn number(value: &Value, names: &[&str]) -> Option<u64> {
    names
        .iter()
        .find_map(|name| value.get(*name).and_then(Value::as_u64))
}

fn expiry_ms(value: &Value) -> u64 {
    if let Some(expires_at) = number(value, &["expiresAt", "expires_at"]) {
        return if expires_at < 10_000_000_000 {
            expires_at.saturating_mul(1000)
        } else {
            expires_at
        };
    }
    let seconds = number(value, &["expires_in", "expiresIn"]).unwrap_or(3600);
    now_ms().saturating_add(seconds.saturating_mul(1000))
}

fn scope_from_account(org: &str, email: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"syzygy:claude-code:account:v1\0");
    digest.update(
        serde_json::to_vec(&(org, email.trim().to_lowercase())).expect("strings serialize"),
    );
    format!("{:x}", digest.finalize())
}

fn scope_from_token(token: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"syzygy:claude-code:token:v1\0");
    digest.update(token.as_bytes());
    format!("{:x}", digest.finalize())
}

fn account_identity() -> Option<(String, String)> {
    for path in account_paths() {
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let account = value.get("oauthAccount").unwrap_or(&value);
        let org = string(
            account,
            &["organizationUuid", "orgId", "org_id", "organization_id"],
        );
        let email = string(account, &["emailAddress", "email", "email_address"]);
        if let (Some(org), Some(email)) = (org, email) {
            return Some((org.to_owned(), email.to_owned()));
        }
    }
    None
}

struct Loaded {
    access: String,
    refresh: Option<String>,
    expires_at: u64,
    stored_scope: Option<String>,
    path: Option<PathBuf>,
}

fn load_credentials() -> Result<Loaded, ProviderError> {
    for name in ["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_AUTH_TOKEN"] {
        if let Some(token) = env::var(name)
            .ok()
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())
        {
            return Ok(Loaded {
                access: token,
                refresh: None,
                expires_at: 0,
                stored_scope: None,
                path: None,
            });
        }
    }
    let path = credentials_path().ok_or_else(not_signed_in)?;
    let bytes = fs::read(&path).map_err(|_| not_signed_in())?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| ProviderError::auth("the Claude Code credential file is unreadable"))?;
    let oauth = value.get("claudeAiOauth").unwrap_or(&value);
    let access = string(oauth, &["accessToken", "access_token"])
        .ok_or_else(not_signed_in)?
        .to_owned();
    let refresh = string(oauth, &["refreshToken", "refresh_token"]).map(str::to_owned);
    let expires_at = number(oauth, &["expiresAt", "expires_at"])
        .map(|value| {
            if value < 10_000_000_000 {
                value.saturating_mul(1000)
            } else {
                value
            }
        })
        .unwrap_or(0);
    let stored_scope = string(oauth, &["syzygyScope"]).map(str::to_owned);
    Ok(Loaded {
        access,
        refresh,
        expires_at,
        stored_scope,
        path: Some(path),
    })
}

pub fn subscription_scope() -> Result<String, ProviderError> {
    let loaded = load_credentials()?;
    Ok(loaded
        .stored_scope
        .or_else(|| account_identity().map(|(org, email)| scope_from_account(&org, &email)))
        .unwrap_or_else(|| scope_from_token(&loaded.access)))
}

struct State {
    access: String,
    refresh: Option<String>,
    expires_at: u64,
    path: Option<PathBuf>,
}

pub(crate) struct Subscription {
    scope: String,
    state: Mutex<State>,
    token_url: String,
    http: Client,
}

impl Subscription {
    pub(crate) fn load() -> Result<Self, ProviderError> {
        let loaded = load_credentials()?;
        let scope = loaded
            .stored_scope
            .or_else(|| account_identity().map(|(org, email)| scope_from_account(&org, &email)))
            .unwrap_or_else(|| scope_from_token(&loaded.access));
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|_| ProviderError::invalid("could not build the Claude Code client"))?;
        Ok(Self {
            scope,
            state: Mutex::new(State {
                access: loaded.access,
                refresh: loaded.refresh,
                expires_at: loaded.expires_at,
                path: loaded.path,
            }),
            token_url: oauth_token_url(),
            http,
        })
    }

    #[cfg(test)]
    pub(crate) fn from_token(token: &str, scope: &str) -> Self {
        Self {
            scope: scope.into(),
            state: Mutex::new(State {
                access: token.into(),
                refresh: None,
                expires_at: 0,
                path: None,
            }),
            token_url: oauth_token_url(),
            http: Client::new(),
        }
    }

    pub(crate) fn scope(&self) -> &str {
        &self.scope
    }

    pub(crate) fn bearer(&self) -> Result<String, ProviderError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.access.is_empty() {
            return Err(not_signed_in());
        }
        let now = now_ms();
        if state.expires_at == 0 || now.saturating_add(60_000) < state.expires_at {
            return Ok(state.access.clone());
        }
        if state.refresh.is_some() {
            return self.refresh(&mut state);
        }
        if now < state.expires_at {
            return Ok(state.access.clone());
        }
        Err(expired())
    }

    fn refresh(&self, state: &mut State) -> Result<String, ProviderError> {
        let refresh = state.refresh.clone().ok_or_else(expired)?;
        let body = json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh,
            "client_id": OAUTH_CLIENT_ID,
            "scope": OAUTH_SCOPE,
        });
        let response = deliver(|| self.http.post(&self.token_url).json(&body), None, LABEL)?;
        if !response.status().is_success() {
            return Err(ProviderError::auth(format!(
                "Claude Code could not renew the subscription sign-in ({})",
                response.status().as_u16()
            )));
        }
        let value: Value = serde_json::from_reader(response.take(1024 * 1024))
            .map_err(|_| ProviderError::auth("Claude Code returned an unreadable token grant"))?;
        let access = string(&value, &["access_token", "accessToken"])
            .ok_or_else(|| ProviderError::auth("Claude Code returned no access token"))?
            .to_owned();
        let refresh = string(&value, &["refresh_token", "refreshToken"])
            .map(str::to_owned)
            .or_else(|| state.refresh.clone());
        let expires_at = expiry_ms(&value);
        state.access = access.clone();
        state.refresh = refresh.clone();
        state.expires_at = expires_at;
        if let Some(path) = &state.path {
            save_tokens(
                path,
                &access,
                refresh.as_deref(),
                expires_at,
                Some(&self.scope),
            )?;
        }
        Ok(access)
    }
}

fn save_tokens(
    path: &Path,
    access: &str,
    refresh: Option<&str>,
    expires_at: u64,
    scope: Option<&str>,
) -> Result<(), ProviderError> {
    let mut value: Value = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| json!({}));
    if !value.is_object() {
        value = json!({});
    }
    if !value.get("claudeAiOauth").is_some_and(Value::is_object) {
        value
            .as_object_mut()
            .expect("object")
            .insert("claudeAiOauth".into(), json!({}));
    }
    let oauth = value
        .get_mut("claudeAiOauth")
        .and_then(Value::as_object_mut)
        .expect("oauth object");
    oauth.insert("accessToken".into(), access.into());
    if let Some(refresh) = refresh {
        oauth.insert("refreshToken".into(), refresh.into());
    }
    oauth.insert("expiresAt".into(), json!(expires_at));
    if let Some(scope) = scope {
        oauth.insert("syzygyScope".into(), scope.into());
    }
    write_private(
        path,
        &serde_json::to_vec(&value).map_err(|_| {
            ProviderError::invalid("could not encode the Claude Code credential file")
        })?,
    )
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), ProviderError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|_| {
            ProviderError::invalid("could not create the Claude Code configuration directory")
        })?;
    }
    fs::write(path, bytes)
        .map_err(|_| ProviderError::invalid("could not save the Claude Code credential file"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

pub fn sign_out() -> Result<(), ProviderError> {
    let Some(path) = credentials_path() else {
        return Ok(());
    };
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(ProviderError::invalid(
            "could not remove the Claude Code sign-in",
        )),
    }
}

fn oauth_authorize_url() -> String {
    env::var("ANTHROPIC_OAUTH_AUTHORIZE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| OAUTH_AUTHORIZE.into())
}

fn oauth_token_url() -> String {
    env::var("ANTHROPIC_OAUTH_TOKEN_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| OAUTH_TOKEN.into())
}

fn random_value() -> Result<String, ProviderError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| ProviderError::invalid("could not generate Claude Code sign-in randomness"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn authorize_url(verifier: &str, state: &str) -> Result<Url, ProviderError> {
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = Url::parse(&oauth_authorize_url())
        .map_err(|_| ProviderError::invalid("invalid Claude Code authorization endpoint"))?;
    url.query_pairs_mut().extend_pairs([
        ("code", "true"),
        ("client_id", OAUTH_CLIENT_ID),
        ("response_type", "code"),
        ("redirect_uri", OAUTH_REDIRECT),
        ("scope", OAUTH_SCOPE),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("state", state),
    ]);
    Ok(url)
}

fn parse_code(pasted: &str, expected_state: &str) -> Result<String, ProviderError> {
    let text = pasted.trim();
    let (code, state) = if let Ok(url) = Url::parse(text) {
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        (query.get("code").cloned(), query.get("state").cloned())
    } else if let Some((code, state)) = text.split_once('#') {
        (Some(code.trim().to_owned()), Some(state.trim().to_owned()))
    } else if text.contains("code=") && text.contains("state=") {
        let url = Url::parse(&format!("http://localhost/?{text}"))
            .map_err(|_| ProviderError::invalid("invalid Claude Code authorization code"))?;
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        (query.get("code").cloned(), query.get("state").cloned())
    } else {
        (Some(text.to_owned()), None)
    };
    let code = code
        .filter(|code| !code.trim().is_empty())
        .ok_or_else(|| ProviderError::invalid("Claude Code authorization returned no code"))?;
    let state = state.ok_or_else(|| {
        ProviderError::auth("the pasted Claude Code authorization code had no state")
    })?;
    if state != expected_state {
        return Err(ProviderError::auth(
            "the pasted Claude Code authorization code did not match this sign-in",
        ));
    }
    Ok(code)
}

fn response_account(value: &Value) -> Option<(String, String, Option<String>)> {
    let account = value.get("account").unwrap_or(&Value::Null);
    let organization = value.get("organization").unwrap_or(&Value::Null);
    let email = string(account, &["email_address", "emailAddress", "email"])
        .or_else(|| string(value, &["email_address", "emailAddress", "email"]))?;
    let account_uuid = string(account, &["uuid", "accountUuid", "account_uuid", "id"])
        .or_else(|| string(value, &["account_uuid", "accountUuid"]));
    let org = string(
        organization,
        &["uuid", "organizationUuid", "organization_uuid", "id"],
    )
    .or_else(|| string(value, &["organization_uuid", "organizationUuid", "orgId"]))?;
    Some((
        org.to_owned(),
        email.to_owned(),
        account_uuid.map(str::to_owned),
    ))
}

fn remember_account(org: &str, email: &str, account_uuid: Option<&str>) {
    let path = account_paths()
        .into_iter()
        .find(|path| path.exists())
        .or_else(|| {
            explicit_config_dir()
                .map(|dir| dir.join(".claude.json"))
                .or_else(|| home_dir().map(|home| home.join(".claude.json")))
        });
    let Some(path) = path else {
        return;
    };
    let mut value: Value = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let account = value
        .as_object_mut()
        .expect("object")
        .entry("oauthAccount")
        .or_insert_with(|| json!({}));
    let Some(account) = account.as_object_mut() else {
        return;
    };
    account.insert("organizationUuid".into(), org.into());
    account.insert("emailAddress".into(), email.into());
    if let Some(uuid) = account_uuid {
        account.insert("accountUuid".into(), uuid.into());
    }
    let _ = write_private(
        &path,
        serde_json::to_vec(&value).unwrap_or_default().as_slice(),
    );
}

fn exchange(code: &str, state: &str, verifier: &str) -> Result<Value, ProviderError> {
    let client = Client::builder()
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|_| ProviderError::invalid("could not build the Claude Code client"))?;
    let url = oauth_token_url();
    let body = json!({
        "grant_type": "authorization_code",
        "code": code,
        "state": state,
        "client_id": OAUTH_CLIENT_ID,
        "redirect_uri": OAUTH_REDIRECT,
        "code_verifier": verifier,
    });
    let response = deliver(|| client.post(&url).json(&body), None, LABEL)?;
    if !response.status().is_success() {
        return Err(ProviderError::auth(format!(
            "Claude Code sign-in was refused ({})",
            response.status().as_u16()
        )));
    }
    serde_json::from_reader(response.take(1024 * 1024))
        .map_err(|_| ProviderError::auth("Claude Code returned an unreadable sign-in grant"))
}

pub fn sign_in(
    launch: impl FnOnce(&Url) -> io::Result<()>,
    read_code: impl FnOnce() -> io::Result<String>,
) -> Result<String, ProviderError> {
    let verifier = random_value()?;
    let state = random_value()?;
    let url = authorize_url(&verifier, &state)?;
    launch(&url).map_err(|_| ProviderError::auth("could not open the Claude Code sign-in URL"))?;
    let pasted =
        read_code().map_err(|_| ProviderError::auth("could not read the Claude Code code"))?;
    let code = parse_code(&pasted, &state)?;
    let grant = exchange(&code, &state, &verifier)?;
    let access = string(&grant, &["access_token", "accessToken"])
        .ok_or_else(|| ProviderError::auth("Claude Code returned no access token"))?
        .to_owned();
    let refresh = string(&grant, &["refresh_token", "refreshToken"]).map(str::to_owned);
    let expires_at = expiry_ms(&grant);
    let granted_scope = string(&grant, &["scope"]).map(str::to_owned);
    if let Some((org, email, uuid)) = response_account(&grant) {
        remember_account(&org, &email, uuid.as_deref());
    }
    let scope = account_identity()
        .map(|(org, email)| scope_from_account(&org, &email))
        .unwrap_or_else(|| scope_from_token(&access));
    let path = credentials_path()
        .ok_or_else(|| ProviderError::auth("set HOME to store the Claude Code sign-in"))?;
    let scopes: Vec<String> = granted_scope
        .or_else(|| {
            fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .and_then(|value| {
                    let oauth = value.get("claudeAiOauth").unwrap_or(&value);
                    oauth.get("scopes").and_then(Value::as_array).cloned()
                })
                .map(|scopes| {
                    scopes
                        .into_iter()
                        .filter_map(|value| value.as_str().map(str::to_owned))
                        .collect()
                })
        })
        .map(|text| text.split_ascii_whitespace().map(str::to_owned).collect())
        .filter(|scopes: &Vec<String>| !scopes.is_empty())
        .unwrap_or_else(|| vec!["user:inference".into(), "user:profile".into()]);
    let mut value: Value = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    if !value.get("claudeAiOauth").is_some_and(Value::is_object) {
        value
            .as_object_mut()
            .expect("object")
            .insert("claudeAiOauth".into(), json!({}));
    }
    let oauth: &mut Map<String, Value> = value
        .get_mut("claudeAiOauth")
        .and_then(Value::as_object_mut)
        .expect("oauth object");
    oauth.insert("accessToken".into(), access.into());
    if let Some(refresh) = refresh {
        oauth.insert("refreshToken".into(), refresh.into());
    }
    oauth.insert("expiresAt".into(), json!(expires_at));
    oauth.insert("scopes".into(), json!(scopes));
    oauth.insert("syzygyScope".into(), scope.clone().into());
    write_private(
        &path,
        &serde_json::to_vec(&value).map_err(|_| {
            ProviderError::invalid("could not encode the Claude Code credential file")
        })?,
    )?;
    Ok(scope)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(error.kind, syzygy_runtime_contracts::model::ErrorKind::Auth);
        assert!(parse_code("abc", "state").is_err());
    }
}
