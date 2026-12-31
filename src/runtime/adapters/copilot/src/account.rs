//! GitHub device-flow sign-in and Syzygy's own Copilot grant.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use reqwest::{Client, header};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use syzygy_local_home::{directory, ensure_private, protect, unprotect};
use syzygy_provider_http::deliver;
use syzygy_runtime_contracts::model::ProviderError;
use syzygy_runtime_storage::{read_projection, replace_projection};

use crate::http::{self, LABEL};

pub(crate) const USER_AGENT: &str = concat!("Syzygy/", env!("CARGO_PKG_VERSION"));
pub(crate) const API_VERSION: &str = "2026-06-01";
/// Replace with Syzygy's own GitHub OAuth app client ID when issued.
pub(crate) const LOGIN_CLIENT_ID: &str = "Ov23li8tweQw6odWQebz";
const LOGIN_SCOPE: &str = "read:user";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const LABEL_ID: &str = "GitHub";
const GRANT_FILE: &str = "copilot.grant";

/// Where the GitHub device flow and Copilot API live.
#[derive(Clone, Debug)]
pub struct Endpoints {
    pub device_code: String,
    pub access_token: String,
    pub user: String,
    pub api: String,
}

impl Endpoints {
    pub fn github() -> Self {
        Self {
            device_code: "https://github.com/login/device/code".into(),
            access_token: "https://github.com/login/oauth/access_token".into(),
            user: "https://api.github.com/user".into(),
            api: "https://api.githubcopilot.com".into(),
        }
    }
}

impl Default for Endpoints {
    fn default() -> Self {
        Self::github()
    }
}

/// The code a person enters on GitHub's verification page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceLogin {
    pub verification_uri: String,
    pub user_code: String,
    pub expires_in: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Grant {
    pub(crate) access_token: String,
    pub(crate) scope: String,
}

fn not_connected() -> ProviderError {
    ProviderError::auth(
        "GitHub Copilot is not connected; run `syzygy login --provider github-copilot` to sign in",
    )
}

fn unreadable() -> ProviderError {
    ProviderError::auth(
        "the GitHub Copilot grant is unreadable; run `syzygy login --provider github-copilot` to \
         sign in again",
    )
}

pub(crate) fn account_scope(id: &str, login: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"syzygy:github-copilot:user:v1\0");
    digest.update(
        serde_json::to_vec(&(id, login.trim().to_ascii_lowercase())).expect("strings serialize"),
    );
    format!("{:x}", digest.finalize())
}

/// Syzygy's own GitHub Copilot connection. It owns `copilot.grant` in the
/// Syzygy data directory and never writes another application's files.
#[derive(Clone)]
pub struct Store {
    directory: PathBuf,
    endpoints: Endpoints,
}

struct Device {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    interval: u64,
}

impl Store {
    pub fn default_location() -> Result<Self, ProviderError> {
        let directory = directory()
            .map_err(|_| ProviderError::invalid("set SYZYGY_HOME to a private directory"))?;
        Self::at(directory)
    }

    pub fn at(directory: impl Into<PathBuf>) -> Result<Self, ProviderError> {
        Self::with_endpoints(directory, Endpoints::github())
    }

    pub fn with_endpoints(
        directory: impl Into<PathBuf>,
        endpoints: Endpoints,
    ) -> Result<Self, ProviderError> {
        let directory = directory.into();
        ensure_private(&directory).map_err(|error| ProviderError::invalid(error.to_string()))?;
        Ok(Self {
            directory,
            endpoints,
        })
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn endpoints(&self) -> &Endpoints {
        &self.endpoints
    }

    pub fn scope(&self) -> Result<String, ProviderError> {
        Ok(self.grant()?.scope)
    }

    pub(crate) fn grant(&self) -> Result<Grant, ProviderError> {
        let path = self.directory.join(GRANT_FILE);
        let bytes = match read_projection(&path) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Err(not_connected()),
            Err(_) => return Err(unreadable()),
        };
        let bytes = unprotect(&bytes).map_err(|_| unreadable())?;
        serde_json::from_slice(&bytes).map_err(|_| unreadable())
    }

    fn save_grant(&self, grant: &Grant) -> Result<(), ProviderError> {
        let bytes = serde_json::to_vec(grant)
            .map_err(|_| ProviderError::invalid("could not encode the GitHub Copilot grant"))?;
        let protected = protect(&bytes)
            .map_err(|_| ProviderError::invalid("could not protect the GitHub Copilot grant"))?;
        replace_projection(&self.directory.join(GRANT_FILE), &protected)
            .map_err(|_| ProviderError::invalid("could not save the GitHub Copilot grant"))
    }

    pub(crate) fn client(&self) -> Result<Client, ProviderError> {
        http::client(Duration::from_secs(15), Duration::from_secs(30))
    }

    fn request_device(&self, client: &Client) -> Result<Device, ProviderError> {
        let url = &self.endpoints.device_code;
        let response = deliver(
            || {
                client
                    .post(url)
                    .header(header::ACCEPT, "application/json")
                    .json(&json!({"client_id": LOGIN_CLIENT_ID, "scope": LOGIN_SCOPE}))
            },
            None,
            LABEL,
        )?;
        let status = response.status();
        let headers = response.headers().clone();
        if !status.is_success() {
            return Err(http::refuse(
                status.as_u16(),
                &headers,
                response,
                "GitHub device sign-in was refused",
            ));
        }
        let value = http::read_json(response)?;
        if let Some(error) = value["error"].as_str() {
            let detail = value["error_description"].as_str().unwrap_or(error);
            return Err(ProviderError::auth(format!(
                "GitHub device sign-in was refused: {detail}"
            )));
        }
        let text = |name: &str| {
            value[name]
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        Ok(Device {
            device_code: text("device_code")
                .ok_or_else(|| ProviderError::invalid("GitHub returned no device code"))?,
            user_code: text("user_code")
                .ok_or_else(|| ProviderError::invalid("GitHub returned no user code"))?,
            verification_uri: text("verification_uri")
                .or_else(|| text("verification_uri_complete"))
                .ok_or_else(|| ProviderError::invalid("GitHub returned no verification page"))?,
            expires_in: value["expires_in"].as_u64().unwrap_or(900),
            interval: value["interval"].as_u64().unwrap_or(5),
        })
    }

    fn poll_token(&self, client: &Client, device: &Device) -> Result<String, ProviderError> {
        let deadline = Instant::now() + Duration::from_secs(device.expires_in.max(1));
        let mut interval = device.interval;
        loop {
            if Instant::now() >= deadline {
                return Err(ProviderError::auth(
                    "GitHub Copilot sign-in expired; run `syzygy login --provider github-copilot` \
                     again",
                ));
            }
            let url = &self.endpoints.access_token;
            let response = deliver(
                || {
                    client
                        .post(url)
                        .header(header::ACCEPT, "application/json")
                        .json(&json!({
                            "client_id": LOGIN_CLIENT_ID,
                            "device_code": device.device_code,
                            "grant_type": DEVICE_GRANT
                        }))
                },
                None,
                LABEL,
            )?;
            let status = response.status();
            let headers = response.headers().clone();
            if !status.is_success() {
                return Err(http::refuse(
                    status.as_u16(),
                    &headers,
                    response,
                    "GitHub device sign-in was refused",
                ));
            }
            let value = http::read_json(response)?;
            if let Some(token) = value["access_token"]
                .as_str()
                .map(str::trim)
                .filter(|token| !token.is_empty())
            {
                return Ok(token.to_owned());
            }
            match value["error"].as_str() {
                Some("authorization_pending") => {}
                Some("slow_down") => {
                    interval = value["interval"]
                        .as_u64()
                        .filter(|seconds| *seconds > 0)
                        .unwrap_or_else(|| interval.saturating_add(5));
                }
                Some(error) => {
                    let detail = value["error_description"].as_str().unwrap_or(error);
                    return Err(ProviderError::auth(format!(
                        "GitHub Copilot sign-in failed: {detail}"
                    )));
                }
                None => {
                    return Err(ProviderError::invalid(
                        "GitHub returned an unreadable sign-in response",
                    ));
                }
            }
            let wait = if interval == 0 {
                Duration::from_millis(5)
            } else {
                Duration::from_secs(interval)
            };
            std::thread::sleep(wait);
        }
    }

    fn scope_for(&self, client: &Client, token: &str) -> Result<String, ProviderError> {
        let url = &self.endpoints.user;
        let response = deliver(
            || {
                client
                    .get(url)
                    .bearer_auth(token)
                    .header(header::ACCEPT, "application/vnd.github+json")
            },
            None,
            LABEL_ID,
        )?;
        let status = response.status();
        let headers = response.headers().clone();
        if !status.is_success() {
            return Err(http::refuse(
                status.as_u16(),
                &headers,
                response,
                "GitHub Copilot could not read the GitHub account",
            ));
        }
        let value = http::read_json(response)?;
        let id = value["id"]
            .as_u64()
            .map(|id| id.to_string())
            .or_else(|| value["id"].as_str().map(str::to_owned))
            .filter(|id| !id.is_empty())
            .ok_or_else(|| ProviderError::invalid("GitHub returned no account identity"))?;
        let login = value["login"].as_str().unwrap_or_default();
        Ok(account_scope(&id, login))
    }

    /// Run GitHub's device sign-in, show the code, poll for the token, read
    /// the account identity, and store Syzygy's own grant.
    pub fn sign_in(
        &self,
        on_code: impl FnOnce(&DeviceLogin) -> io::Result<()>,
    ) -> Result<String, ProviderError> {
        let client = self.client()?;
        let device = self.request_device(&client)?;
        let login = DeviceLogin {
            verification_uri: device.verification_uri.clone(),
            user_code: device.user_code.clone(),
            expires_in: device.expires_in,
        };
        on_code(&login).map_err(|_| ProviderError::auth("GitHub Copilot sign-in was cancelled"))?;
        let token = self.poll_token(&client, &device)?;
        let scope = self.scope_for(&client, &token)?;
        self.save_grant(&Grant {
            access_token: token,
            scope: scope.clone(),
        })?;
        Ok(scope)
    }

    /// Remove only Syzygy's grant. Never touch another application's files.
    pub fn sign_out(&self) -> Result<(), ProviderError> {
        match fs::remove_file(self.directory.join(GRANT_FILE)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(ProviderError::invalid(
                "could not remove the GitHub Copilot grant",
            )),
        }
    }

    #[cfg(test)]
    pub(crate) fn store_grant(&self, token: &str, login: &str) -> Result<String, ProviderError> {
        let scope = account_scope("12345", login);
        self.save_grant(&Grant {
            access_token: token.into(),
            scope: scope.clone(),
        })?;
        Ok(scope)
    }
}

pub fn sign_in(
    on_code: impl FnOnce(&DeviceLogin) -> io::Result<()>,
) -> Result<String, ProviderError> {
    Store::default_location()?.sign_in(on_code)
}

pub fn sign_out() -> Result<(), ProviderError> {
    Store::default_location()?.sign_out()
}

pub fn scope() -> Result<String, ProviderError> {
    Store::default_location()?.scope()
}
