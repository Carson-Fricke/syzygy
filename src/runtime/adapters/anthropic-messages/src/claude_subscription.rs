//! Claude Code subscription OAuth and Syzygy's own grant.
//!
//! Syzygy keeps the Claude subscription tokens and account scope in its own
//! protected `claude.grant` under `SYZYGY_HOME`. Claude Code's configuration
//! files are read only when `syzygy login --provider claude-subscription`
//! imports an existing sign-in, and are never written. Signing out removes only
//! Syzygy's grant.

// IMPORTANT PRODUCTION CODE - do not modify without explicitly asking the user

use std::{
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use syzygy_provider_http::deliver;
use syzygy_runtime_contracts::model::ProviderError;
use syzygy_runtime_storage::{read_projection, replace_projection};

pub(crate) const REQUEST_VERSION: &str = "2023-06-01";
pub(crate) const BETAS: &str = "claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14,context-management-2025-06-27,per-turn-control-2026-07-01,mid-conversation-tool-changes-2026-07-01,thinking-token-count-2026-05-13,advanced-tool-use-2025-11-20,effort-2025-11-24,extended-cache-ttl-2025-04-11";
pub(crate) const USER_AGENT: &str = "claude-cli/2.1.355 (external, cli)";
pub(crate) const BILLING_HEADER: &str =
    "x-anthropic-billing-header: cc_version=2.1.355.479; cc_entrypoint=cli;";

const LABEL: &str = "Claude Code";
const OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const OAUTH_AUTHORIZE: &str = "https://claude.com/cai/oauth/authorize";
const OAUTH_TOKEN: &str = "https://platform.claude.com/v1/oauth/token";
const OAUTH_REDIRECT: &str = "https://platform.claude.com/oauth/code/callback";
const OAUTH_SCOPE: &str = "org:create_api_key user:profile user:inference";
const GRANT_FILE: &str = "claude.grant";

fn not_connected() -> ProviderError {
    ProviderError::auth(
        "Claude Code subscription is not connected; run `syzygy login --provider \
         claude-subscription` to sign in",
    )
}

fn not_signed_in() -> ProviderError {
    ProviderError::auth(
        "Claude Code is not signed in; run `claude auth login` or sign in with `syzygy login \
         --provider claude-subscription`, or set CLAUDE_CODE_OAUTH_TOKEN",
    )
}

fn expired() -> ProviderError {
    ProviderError::auth(
        "Claude Code subscription sign-in expired; run `claude auth login` and reconnect with \
         `syzygy login --provider claude-subscription`",
    )
}

fn unreadable_grant() -> ProviderError {
    ProviderError::auth(
        "the Claude Code subscription grant is unreadable; run `syzygy login --provider \
         claude-subscription` to sign in again",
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

fn syzygy_home() -> Option<PathBuf> {
    env::var_os("SYZYGY_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".syzygy")))
}

/// The paths one connection resolves: Syzygy's grant, Claude Code's files for
/// the login import, and any token supplied through the environment.
struct Paths {
    home: Option<PathBuf>,
    config: Option<PathBuf>,
    accounts: Vec<PathBuf>,
    token: Option<String>,
}

impl Paths {
    fn from_env() -> Self {
        let explicit = explicit_config_dir();
        let config = explicit
            .clone()
            .or_else(|| home_dir().map(|home| home.join(".claude")));
        let mut accounts = Vec::new();
        if let Some(dir) = &explicit {
            accounts.push(dir.join(".claude.json"));
        }
        if let Some(home) = home_dir() {
            accounts.push(home.join(".claude.json"));
        }
        if explicit.is_none()
            && let Some(dir) = &config
        {
            accounts.push(dir.join(".claude.json"));
        }
        accounts.dedup();
        let token = ["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_AUTH_TOKEN"]
            .iter()
            .find_map(|name| {
                env::var(name)
                    .ok()
                    .map(|token| token.trim().to_owned())
                    .filter(|token| !token.is_empty())
            });
        Self {
            home: syzygy_home(),
            config,
            accounts,
            token,
        }
    }

    fn credentials(&self) -> Option<PathBuf> {
        self.config
            .as_ref()
            .map(|dir| dir.join(".credentials.json"))
    }

    fn grant(&self) -> Option<PathBuf> {
        self.home.as_ref().map(|home| home.join(GRANT_FILE))
    }
}

/// Syzygy's own Claude subscription grant. It holds the tokens and the chat
/// account scope; Claude Code keeps custody of its separate sign-in.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: u64,
    scope: String,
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

fn account_identity(paths: &Paths) -> Option<(String, String)> {
    for path in &paths.accounts {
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

struct Imported {
    access: String,
    refresh: Option<String>,
    expires_at: u64,
    legacy_scope: Option<String>,
}

fn read_claude_code_login(paths: &Paths) -> Result<Imported, ProviderError> {
    if let Some(token) = paths.token.clone() {
        return Ok(Imported {
            access: token,
            refresh: None,
            expires_at: 0,
            legacy_scope: None,
        });
    }
    let path = paths.credentials().ok_or_else(not_signed_in)?;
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
    let legacy_scope = string(oauth, &["syzygyScope"]).map(str::to_owned);
    Ok(Imported {
        access,
        refresh,
        expires_at,
        legacy_scope,
    })
}

fn load_grant(paths: &Paths) -> Result<Option<(Grant, PathBuf)>, ProviderError> {
    let Some(path) = paths.grant() else {
        return Ok(None);
    };
    let bytes = match read_projection(&path) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(_) => return Err(unreadable_grant()),
    };
    let bytes = unprotect(&bytes).map_err(|_| unreadable_grant())?;
    let grant: Grant = serde_json::from_slice(&bytes).map_err(|_| unreadable_grant())?;
    Ok(Some((grant, path)))
}

fn write_grant(path: &Path, grant: &Grant) -> Result<(), ProviderError> {
    let bytes = serde_json::to_vec(grant)
        .map_err(|_| ProviderError::invalid("could not encode the Claude subscription grant"))?;
    let protected = protect(&bytes)
        .map_err(|_| ProviderError::invalid("could not protect the Claude subscription grant"))?;
    replace_projection(path, &protected)
        .map_err(|_| ProviderError::invalid("could not save the Claude subscription grant"))
}

fn save_grant(paths: &Paths, grant: &Grant) -> Result<(), ProviderError> {
    let home = paths
        .home
        .as_ref()
        .ok_or_else(|| ProviderError::auth("set SYZYGY_HOME to a private directory"))?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(home)
        .map_err(|_| ProviderError::invalid("could not create the Syzygy data directory"))?;
    write_grant(&home.join(GRANT_FILE), grant)
}

/// Import the Claude Code sign-in already on this computer into Syzygy's own
/// grant. Claude Code's files are read only and never changed.
pub fn connect() -> Result<String, ProviderError> {
    connect_with(&Paths::from_env())
}

fn connect_with(paths: &Paths) -> Result<String, ProviderError> {
    let imported = read_claude_code_login(paths)?;
    let account_scope =
        account_identity(paths).map(|(org, email)| scope_from_account(&org, &email));
    let scope = imported
        .legacy_scope
        .clone()
        .or(account_scope)
        .unwrap_or_else(|| scope_from_token(&imported.access));
    save_grant(
        paths,
        &Grant {
            access_token: imported.access,
            refresh_token: imported.refresh,
            expires_at: imported.expires_at,
            scope: scope.clone(),
        },
    )?;
    Ok(scope)
}

pub fn subscription_scope() -> Result<String, ProviderError> {
    subscription_scope_with(&Paths::from_env())
}

fn subscription_scope_with(paths: &Paths) -> Result<String, ProviderError> {
    load_grant(paths)?
        .map(|(grant, _)| grant.scope)
        .ok_or_else(not_connected)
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
        Self::load_with(&Paths::from_env(), &oauth_token_url())
    }

    fn load_with(paths: &Paths, token_url: &str) -> Result<Self, ProviderError> {
        let (grant, path) = load_grant(paths)?.ok_or_else(not_connected)?;
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|_| ProviderError::invalid("could not build the Claude Code client"))?;
        Ok(Self {
            scope: grant.scope,
            state: Mutex::new(State {
                access: grant.access_token,
                refresh: grant.refresh_token,
                expires_at: grant.expires_at,
                path: Some(path),
            }),
            token_url: token_url.into(),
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
            write_grant(
                path,
                &Grant {
                    access_token: access.clone(),
                    refresh_token: refresh,
                    expires_at,
                    scope: self.scope.clone(),
                },
            )?;
        }
        Ok(access)
    }
}

#[cfg(unix)]
fn protect(bytes: &[u8]) -> io::Result<Vec<u8>> {
    Ok(bytes.to_vec())
}
#[cfg(unix)]
use protect as unprotect;

#[cfg(windows)]
fn protect(bytes: &[u8]) -> io::Result<Vec<u8>> {
    dpapi(bytes, true)
}
#[cfg(windows)]
fn unprotect(bytes: &[u8]) -> io::Result<Vec<u8>> {
    dpapi(bytes, false)
}

#[cfg(windows)]
fn dpapi(bytes: &[u8], encrypt: bool) -> io::Result<Vec<u8>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes
            .len()
            .try_into()
            .map_err(|_| io::Error::other("credential is too large"))?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // Both APIs read the input for the duration of the call and allocate
    // successful output using LocalAlloc. No machine-wide protection flag is set.
    unsafe {
        let ok = if encrypt {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let result = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData.cast());
        Ok(result)
    }
}

/// Remove only Syzygy's grant. Never delete Claude Code's own credential file.
pub fn sign_out() -> Result<(), ProviderError> {
    sign_out_with(&Paths::from_env())
}

fn sign_out_with(paths: &Paths) -> Result<(), ProviderError> {
    let Some(path) = paths.grant() else {
        return Ok(());
    };
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(ProviderError::invalid(
            "could not remove the Claude subscription grant",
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

fn response_account(value: &Value) -> Option<(String, String)> {
    let account = value.get("account").unwrap_or(&Value::Null);
    let organization = value.get("organization").unwrap_or(&Value::Null);
    let email = string(account, &["email_address", "emailAddress", "email"])
        .or_else(|| string(value, &["email_address", "emailAddress", "email"]))?;
    let org = string(
        organization,
        &["uuid", "organizationUuid", "organization_uuid", "id"],
    )
    .or_else(|| string(value, &["organization_uuid", "organizationUuid", "orgId"]))?;
    Some((org.to_owned(), email.to_owned()))
}

fn exchange(
    code: &str,
    state: &str,
    verifier: &str,
    token_url: &str,
) -> Result<Value, ProviderError> {
    let client = Client::builder()
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|_| ProviderError::invalid("could not build the Claude Code client"))?;
    let body = json!({
        "grant_type": "authorization_code",
        "code": code,
        "state": state,
        "client_id": OAUTH_CLIENT_ID,
        "redirect_uri": OAUTH_REDIRECT,
        "code_verifier": verifier,
    });
    let response = deliver(|| client.post(token_url).json(&body), None, LABEL)?;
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
    sign_in_with(&Paths::from_env(), &oauth_token_url(), launch, read_code)
}

fn sign_in_with(
    paths: &Paths,
    token_url: &str,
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
    let grant = exchange(&code, &state, &verifier, token_url)?;
    let access = string(&grant, &["access_token", "accessToken"])
        .ok_or_else(|| ProviderError::auth("Claude Code returned no access token"))?
        .to_owned();
    let refresh = string(&grant, &["refresh_token", "refreshToken"]).map(str::to_owned);
    let expires_at = expiry_ms(&grant);
    let scope = response_account(&grant)
        .map(|(org, email)| scope_from_account(&org, &email))
        .unwrap_or_else(|| scope_from_token(&access));
    save_grant(
        paths,
        &Grant {
            access_token: access,
            refresh_token: refresh,
            expires_at,
            scope: scope.clone(),
        },
    )?;
    Ok(scope)
}

#[cfg(test)]
#[path = "../tests/unit/claude_subscription.rs"]
mod tests;
