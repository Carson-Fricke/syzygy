//! Each account store and its clones share at most one local stdio process.
//! Reuse only the protocol session. Every caller receives a newly checked grant.
//!
//! The process can answer from the sign-in it loaded when it started, so it is
//! replaced when the CLI's saved sign-in changes, and after `LIFETIME` however
//! busy it is, which covers a sign-in kept in the system keyring.
use super::{Access, Error, Link, PROTOCOL, Protocol, launch};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Child,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant, SystemTime},
};

const LIFETIME: Duration = Duration::from_secs(300);

#[derive(Default)]
pub(crate) struct Services(Mutex<Option<Service>>);

struct Service {
    link: Link,
    server: Server,
    started: Instant,
    sign_in: SignIn,
}

/// The saved sign-in's modification time and size. Its contents are never read.
type SignIn = Option<(SystemTime, u64)>;

fn sign_in(link: &Link) -> SignIn {
    let saved = std::fs::metadata(link.home.join("auth.json")).ok()?;
    Some((saved.modified().ok()?, saved.len()))
}

impl Services {
    pub(crate) fn reset(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    pub(crate) fn access(&self, dir: &Path, link: &Link) -> Result<Access, Error> {
        if !link.executable.is_absolute() || !link.home.is_absolute() {
            return Err(Error::SignIn("Invalid local Codex connection"));
        }
        self.using(link, || launch(dir, &link.executable, Some(&link.home)))
    }

    pub(super) fn using(
        &self,
        link: &Link,
        launch: impl FnOnce() -> Result<Server, Error>,
    ) -> Result<Access, Error> {
        let mut cached = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // Read before a launch, so a change during it replaces the process.
        let sign_in = sign_in(link);
        let pending = cached
            .as_ref()
            .filter(|service| {
                service.link == *link
                    && service.sign_in == sign_in
                    && service.started.elapsed() < LIFETIME
            })
            .and_then(|service| service.server.request());
        let result = match pending {
            Some(pending) => Server::receive(pending),
            None => {
                cached.take();
                let server = launch()?;
                let result = server.read();
                *cached = Some(Service {
                    link: link.clone(),
                    server,
                    started: Instant::now(),
                    sign_in,
                });
                result
            }
        };
        let grant = result.and_then(|(home, grant)| {
            if home != link.home {
                return Err(Error::SignIn(
                    "Codex home changed. Reconnect before starting another chat.",
                ));
            }
            link.validate(grant)
        });
        if grant.is_err() {
            cached.take();
        }
        grant
    }
}

type Reply = Result<(PathBuf, Access), Error>;

pub(super) struct Server {
    child: Arc<Process>,
    requests: mpsc::SyncSender<mpsc::SyncSender<Reply>>,
}

// Both the idle reader and a caller timing out on blocked stdio can reap the
// process. Closing the account store must never wait for a blocked read.
struct Process(Mutex<Option<Child>>);
impl Process {
    fn stop(&self) {
        if let Some(mut child) = self.0.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.child.stop();
    }
}

impl Server {
    pub(super) fn start(
        child: Option<Child>,
        input: impl Write + Send + 'static,
        output: impl Read + Send + 'static,
    ) -> Result<Self, Error> {
        let (requests, rx) = mpsc::sync_channel::<mpsc::SyncSender<Reply>>(0);
        let child = Arc::new(Process(Mutex::new(child)));
        let server = Self {
            child: child.clone(),
            requests,
        };
        std::thread::Builder::new()
            .name("syzygy-codex-account".into())
            .spawn(move || {
                let mut protocol = Protocol::new(input, output);
                while let Ok(reply) = rx.recv_timeout(Duration::from_secs(120)) {
                    let grant = protocol.access();
                    let failed = grant.is_err();
                    if reply.send(grant).is_err() || failed {
                        break;
                    }
                }
                child.stop();
            })
            .map_err(|_| Error::SignIn("Could not start the local Codex account reader"))?;
        Ok(server)
    }

    // A rendezvous with the reader ensures that expiration cannot race
    // submission. Restart only when no grant request was sent.
    fn request(&self) -> Option<mpsc::Receiver<Reply>> {
        let mut child = self.child.0.lock().unwrap_or_else(|e| e.into_inner());
        if child
            .as_mut()
            .is_some_and(|child| !matches!(child.try_wait(), Ok(None)))
        {
            return None;
        }
        drop(child);
        let (tx, rx) = mpsc::sync_channel(1);
        self.requests.send(tx).ok()?;
        Some(rx)
    }

    pub(super) fn read(&self) -> Reply {
        Self::receive(self.request().ok_or(PROTOCOL)?)
    }

    fn receive(rx: mpsc::Receiver<Reply>) -> Reply {
        rx.recv_timeout(Duration::from_secs(30))
            .map_err(|_| Error::SignIn("Timed out reading the local Codex account"))?
    }
}
