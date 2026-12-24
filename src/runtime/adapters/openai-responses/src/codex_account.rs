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
    sync::mpsc,
    time::Duration,
};

/// Bind to a specific installation and workspace. The file contains no bearer,
/// refresh grant or transcript. The CLI retains control of its login.
#[derive(Serialize, Deserialize)]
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
        let (home, access) = request(dir, &executable, home)?;
        Ok((
            Self {
                scope: access.scope.clone(),
                executable,
                home,
            },
            access,
        ))
    }

    pub fn access(&self, dir: &Path) -> Result<Access, Error> {
        if !self.executable.is_absolute() || !self.home.is_absolute() {
            return Err(Error::SignIn("Invalid local Codex connection"));
        }
        let (_, grant) = request(dir, &self.executable, Some(&self.home))?;
        self.validate(grant)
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

fn request(dir: &Path, executable: &Path, home: Option<&Path>) -> Result<(PathBuf, Access), Error> {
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
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = tx.send(exchange(input, output));
    });
    let result = rx.recv_timeout(Duration::from_secs(30));
    let _ = child.kill();
    let _ = child.wait();
    result.map_err(|_| Error::SignIn("Timed out reading the local Codex account"))?
}

const PROTOCOL: Error =
    Error::SignIn("Codex did not return a usable ChatGPT account. Check your Codex sign-in.");
const CHANGED: Error = Error::SignIn("The signed-in Codex account changed during authorization");

fn exchange(mut input: impl Write, output: impl Read) -> Result<(PathBuf, Access), Error> {
    let mut lines = BufReader::new(output.take(4 * 1024 * 1024)).lines();
    let mut rpc = |request: Value| -> Result<Value, Error> {
        writeln!(input, "{request}")
            .and_then(|_| input.flush())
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
    let init = rpc(json!({"id":1,"method":"initialize","params":{
        "clientInfo":{"name":"syzygy","version":env!("CARGO_PKG_VERSION")},
        "capabilities":{"experimentalApi":true}
    }}))?;
    let home = PathBuf::from(init["codexHome"].as_str().ok_or(PROTOCOL)?);
    if !home.is_absolute() {
        return Err(PROTOCOL);
    }
    rpc(json!({"method":"initialized","params":{}}))?;
    let read = |id: u8| json!({"id":id,"method":"account/read","params":{"refreshToken":false}});
    let before = account(&rpc(read(2))?)?;
    let mut auth = rpc(
        json!({"id":3,"method":"getAuthStatus","params":{"includeToken":true,"refreshToken":false}}),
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
    let (scope, workspace) = account(&rpc(read(4))?)?;
    if before.0 != scope {
        return Err(CHANGED);
    }
    Ok((
        home,
        Access {
            scope,
            token,
            workspace: Some(workspace),
        },
    ))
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
