//! Independent ChatGPT and Codex sign-ins shared by local runtime hosts.

use crate::{
    Access, Backend, ChatGpt, HostId, Session, account_error,
    codex_account::{Link, Services},
};
use reqwest::Url;
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};
use syzygy_runtime_contracts::model::{ProviderError, ServedModel};
use syzygy_runtime_storage::replace_projection;

type AccountResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone)]
pub struct AccountStore {
    directory: PathBuf,
    codex: Arc<Services>,
    pub(super) clients: Arc<crate::pool::Clients>,
}

impl AccountStore {
    pub fn default_location() -> io::Result<Self> {
        let home = env::var_os("SYZYGY_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|p| p.join(".syzygy")))
            .ok_or_else(|| io::Error::other("set SYZYGY_HOME to a private directory"))?;
        Self::at(home)
    }

    pub fn at(directory: impl Into<PathBuf>) -> io::Result<Self> {
        let directory = directory.into();
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&directory)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if fs::metadata(&directory)?.permissions().mode() & 0o077 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Syzygy data directory must be private (mode 0700)",
                ));
            }
        }
        Ok(Self {
            directory,
            codex: Default::default(),
            clients: Default::default(),
        })
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    fn lock(&self, backend: Backend) -> io::Result<fs::File> {
        let name = match backend {
            Backend::ChatGpt => "account.lock",
            Backend::Codex => "codex.lock",
        };
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.directory.join(name))?;
        file.lock()?;
        Ok(file)
    }

    fn stored(&self) -> AccountResult<Option<Session>> {
        match fs::read(self.directory.join("account.grant")) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&unprotect(&bytes)?)?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn save(&self, session: &Session) -> AccountResult<()> {
        let protected = protect(&serde_json::to_vec(session)?)?;
        Ok(replace_projection(
            &self.directory.join("account.grant"),
            &protected,
        )?)
    }

    fn codex_link(&self) -> AccountResult<Link> {
        match fs::read(self.directory.join("codex.link")) {
            Ok(bytes) => Ok(serde_json::from_slice(&unprotect(&bytes)?)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Err("Connect Codex with `syzygy login codex` first".into())
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Remove only Syzygy's link. Never revoke a Codex CLI sign-in.
    pub fn disconnect_codex(&self) -> io::Result<()> {
        let _guard = self.lock(Backend::Codex)?;
        self.codex.reset();
        self.clients.clear(Backend::Codex);
        match fs::remove_file(self.directory.join("codex.link")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }

    /// Explicitly link a Codex CLI login. Only the identity fingerprint and
    /// installation paths are retained. Validate the connection before saving.
    pub fn connect_codex(&self, home: Option<&Path>) -> AccountResult<()> {
        let client = ChatGpt::for_backend(Backend::Codex)?;
        let _guard = self.lock(Backend::Codex)?;
        let (link, access) = Link::connect(&self.directory, home)?;
        client.models_for(&access)?;
        self.save_link(&link)
    }

    pub(crate) fn save_link(&self, link: &Link) -> AccountResult<()> {
        let data = protect(&serde_json::to_vec(link)?)?;
        replace_projection(&self.directory.join("codex.link"), &data)?;
        self.codex.reset();
        self.clients.clear(Backend::Codex);
        Ok(())
    }

    pub fn models(&self, client: &ChatGpt) -> Result<Vec<ServedModel>, ProviderError> {
        let access = self.access(client).map_err(account_error)?;
        Ok(client.models_for(&access)?)
    }

    pub(crate) fn access(&self, client: &ChatGpt) -> AccountResult<Access> {
        match client.backend {
            Backend::ChatGpt => Ok(Access::registered(&self.session(client)?)?),
            Backend::Codex => {
                let _guard = self.lock(Backend::Codex)?;
                Ok(self.codex.access(&self.directory, &self.codex_link()?)?)
            }
        }
    }

    pub fn sign_in(
        &self,
        client: &ChatGpt,
        launch: impl FnOnce(&Url) -> io::Result<()>,
    ) -> AccountResult<()> {
        client.require_registered()?;
        let _guard = self.lock(Backend::ChatGpt)?;
        let path = self.directory.join("host.json");
        let host: HostId = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let host = HostId::default();
                replace_projection(&path, &serde_json::to_vec(&host)?)?;
                host
            }
            Err(error) => return Err(error.into()),
        };
        let existing = self.stored()?;
        let session = client.sign_in(&host, existing.as_ref(), launch)?;
        self.save(&session)
    }

    /// A process refreshes the latest stored grant while holding the account
    /// lock, then releases it before the inference request starts.
    pub fn session(&self, client: &ChatGpt) -> AccountResult<Session> {
        client.require_registered()?;
        let _guard = self.lock(Backend::ChatGpt)?;
        let mut session = self.stored()?.ok_or("Sign in with `syzygy login` first")?;
        if session.needs_refresh() {
            crate::auth::stage(client, &mut session)?;
            // Save the rotation before the separate verification-key request.
            self.save(&session)?;
            crate::auth::verify_pending(client, &mut session)?;
            self.save(&session)?;
        }
        Ok(session)
    }

    /// Public ChatGPT account for hosts using `ChatGpt::new()`.
    pub fn replay_scope(&self) -> AccountResult<String> {
        self.scope_for(Backend::ChatGpt)
    }

    /// Identify only the selected account for offline projection, without refreshing.
    pub fn scope_for(&self, backend: Backend) -> AccountResult<String> {
        // Both projections are atomically replaced. An offline identity
        // lookup must not wait behind a network refresh holding the writer lock.
        match backend {
            Backend::ChatGpt => Ok(self
                .stored()?
                .ok_or("Sign in with `syzygy login` first")?
                .replay_scope()),
            Backend::Codex => Ok(self.codex_link()?.scope),
        }
    }

    /// Forget only the public ChatGPT grant.
    pub fn forget(&self) -> io::Result<()> {
        let _guard = self.lock(Backend::ChatGpt)?;
        self.clients.clear(Backend::ChatGpt);
        match fs::remove_file(self.directory.join("account.grant")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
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
