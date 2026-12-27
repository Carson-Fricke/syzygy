//! Explicit Codex account connections use the local App Server account
//! protocol. This client never creates a conversation or submits an inference turn.
use crate::{Access, Error, auth::identity_key};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    env,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

mod service;
use service::Server;
pub(super) use service::Services;

/// Bind to a specific installation and workspace. The file contains no bearer,
/// refresh grant or transcript. The CLI retains control of its login.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Link {
    pub scope: String,
    executable: PathBuf,
    home: PathBuf,
}

impl Link {
    pub fn connect(dir: &Path, home: Option<&Path>) -> Result<(Self, Access), Error> {
        let executable = env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .filter(|p| p.is_absolute())
            .map(|p| p.join(if cfg!(windows) { "codex.exe" } else { "codex" }))
            .find(|p| p.is_file())
            .ok_or(Error::SignIn(
                "Codex CLI is required to connect a Codex account",
            ))?;
        let (home, access) = launch(dir, &executable, home)?.read()?;
        Ok((
            Self {
                scope: access.scope.clone(),
                executable,
                home,
            },
            access,
        ))
    }

    fn validate(&self, grant: Access) -> Result<Access, Error> {
        if self.scope != grant.scope {
            return Err(Error::SignIn(
                "Codex account or workspace changed. Reconnect before starting another chat.",
            ));
        }
        Ok(grant)
    }
}

fn launch(dir: &Path, executable: &Path, home: Option<&Path>) -> Result<Server, Error> {
    let mut command = Command::new(executable);
    command
        .current_dir(dir)
        .args([
            "app-server",
            "--listen",
            "stdio://",
            "--forced-login-method",
            "chatgpt",
            "-c",
            "analytics.enabled=false",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(home) = home {
        command.env("CODEX_HOME", home);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = command
        .spawn()
        .map_err(|_| Error::SignIn("Could not start the local Codex account service"))?;
    let input = child.stdin.take().expect("piped stdin");
    let output = child.stdout.take().expect("piped stdout");
    Server::start(Some(child), input, output)
}

const PROTOCOL: Error =
    Error::SignIn("Codex did not return a usable ChatGPT account. Check your Codex sign-in.");
const CHANGED: Error = Error::SignIn("The signed-in Codex account changed during authorization");

struct Protocol<W, R> {
    input: W,
    output: BufReader<R>,
    home: Option<PathBuf>,
    sequence: u64,
}

impl<W: Write, R: Read> Protocol<W, R> {
    fn new(input: W, output: R) -> Self {
        Self {
            input,
            output: BufReader::new(output),
            home: None,
            sequence: 0,
        }
    }

    fn access(&mut self) -> Result<(PathBuf, Access), Error> {
        // Limit each exchange independently. Keep the buffered reader so an
        // asynchronous notification cannot consume part of the next reply.
        let mut lines = self.output.by_ref().take(4 * 1024 * 1024).lines();
        let mut rpc = |method: &str, params: Value| -> Result<Value, Error> {
            let mut request = json!({"method":method, "params":params});
            if method != "initialized" {
                self.sequence += 1;
                request["id"] = json!(self.sequence);
            }
            writeln!(self.input, "{request}")
                .and_then(|_| self.input.flush())
                .map_err(|_| PROTOCOL)?;
            let Some(id) = request.get("id") else {
                return Ok(Value::Null);
            };
            for line in lines.by_ref() {
                let mut response: Value =
                    serde_json::from_str(&line.map_err(|_| PROTOCOL)?).map_err(|_| PROTOCOL)?;
                if response.get("id") != Some(id) || response.get("method").is_some() {
                    continue;
                }
                return response.get_mut("result").map(Value::take).ok_or(PROTOCOL);
            }
            Err(PROTOCOL)
        };
        if self.home.is_none() {
            let init = rpc(
                "initialize",
                json!({
                    "clientInfo":{"name":"syzygy","version":env!("CARGO_PKG_VERSION")},
                    "capabilities":{"experimentalApi":true}
                }),
            )?;
            let home = PathBuf::from(init["codexHome"].as_str().ok_or(PROTOCOL)?);
            if !home.is_absolute() {
                return Err(PROTOCOL);
            }
            rpc("initialized", json!({}))?;
            self.home = Some(home);
        }
        let read = || json!({"refreshToken":false});
        let before = account(&rpc("account/read", read())?)?;
        let mut auth = rpc(
            "getAuthStatus",
            json!({"includeToken":true,"refreshToken":false}),
        )?;
        if auth["authMethod"] != "chatgpt" {
            return Err(PROTOCOL);
        }
        let Value::String(token) = auth["authToken"].take() else {
            return Err(PROTOCOL);
        };
        if token.is_empty() || token.bytes().any(|c| !c.is_ascii_graphic()) {
            return Err(PROTOCOL);
        }
        let (scope, workspace) = account(&rpc("account/read", read())?)?;
        if before.0 != scope {
            return Err(CHANGED);
        }
        Ok((
            self.home.clone().ok_or(PROTOCOL)?,
            Access {
                scope,
                token,
                workspace: Some(workspace),
            },
        ))
    }
}

#[cfg(test)]
#[path = "../tests/unit/codex_account.rs"]
mod tests;

fn account(snapshot: &Value) -> Result<(String, String), Error> {
    if snapshot["account"]["type"] != "chatgpt" {
        return Err(PROTOCOL);
    }
    let routing = &snapshot["workspaceRouting"];
    if let Some(origin) = routing["backendOrigin"].as_str()
        && origin.trim_end_matches('/') != "https://chatgpt.com"
    {
        return Err(Error::SignIn(
            "This Codex workspace requires a different backend origin",
        ));
    }
    let user = snapshot["userId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(PROTOCOL)?;
    let workspace = routing["chatgptAccountId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(PROTOCOL)?;
    Ok((
        identity_key(&format!("codex/{workspace}"), user),
        workspace.to_string(),
    ))
}
