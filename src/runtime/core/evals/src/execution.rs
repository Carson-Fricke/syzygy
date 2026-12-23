//! Monotonic shared admission and process lifetime. Hosts choose how to
//! schedule workers and how to reconcile external effects after cancellation.
use std::{
    collections::BTreeMap,
    io,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

pub struct Budget {
    started: Instant,
    seconds: f64,
    limits: BTreeMap<String, u64>,
    counts: BTreeMap<String, u64>,
    reason: Option<String>,
}

impl Budget {
    pub fn new(
        seconds: f64,
        limits: BTreeMap<String, u64>,
        counts: BTreeMap<String, u64>,
    ) -> Result<Self, String> {
        if !seconds.is_finite()
            || limits
                .iter()
                .any(|(k, v)| counts.get(k).is_none_or(|n| n > v))
        {
            return Err("invalid budget or prefix".into());
        }
        Ok(Self {
            started: Instant::now(),
            seconds,
            limits,
            counts,
            reason: None,
        })
    }
    pub fn counts(&self) -> &BTreeMap<String, u64> {
        &self.counts
    }
    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }
    pub fn check(&mut self) -> Result<(), String> {
        if self.started.elapsed().as_secs_f64() >= self.seconds {
            self.reason.get_or_insert_with(|| "wall_time".into());
        }
        self.reason.clone().map_or(Ok(()), Err)
    }
    pub fn charge(&mut self, name: &str) -> Result<(), String> {
        self.check()?;
        let n = self.counts.get_mut(name).ok_or("unknown resource")?;
        if self.limits.get(name).is_some_and(|max| *n >= *max) {
            self.reason = Some(name.into());
            return Err(name.into());
        }
        *n += 1;
        Ok(())
    }
}

pub struct Worker {
    child: Option<Child>,
    started: Instant,
    timeout: Duration,
}
impl Worker {
    pub fn spawn(command: &mut Command, timeout: Duration) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let started = Instant::now();
        Ok(Self {
            child: Some(command.spawn()?),
            started,
            timeout,
        })
    }
    pub fn poll(&mut self) -> io::Result<Option<i32>> {
        let child = self
            .child
            .as_mut()
            .ok_or_else(|| io::Error::other("worker closed"))?;
        if let Some(status) = child.try_wait()? {
            self.child = None;
            return Ok(Some(status.code().unwrap_or(-1)));
        }
        if self.started.elapsed() >= self.timeout {
            self.cancel()?;
            return Err(io::Error::new(io::ErrorKind::TimedOut, "worker timeout"));
        }
        Ok(None)
    }
    pub fn cancel(&mut self) -> io::Result<()> {
        if let Some(mut child) = self.child.take() {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                let _ = Command::new("taskkill")
                    .creation_flags(0x08000000)
                    .args(["/pid", &child.id().to_string(), "/T", "/F"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            #[cfg(unix)]
            {
                let _ = Command::new("kill")
                    .args(["-KILL", "--", &format!("-{}", child.id())])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            let _ = child.kill();
            child.wait()?;
        }
        Ok(())
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.cancel();
    }
}
