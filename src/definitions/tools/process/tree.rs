//! A command with everything it starts in turn, so that stopping it leaves
//! nothing behind.
//!
//! On Unix that is its process group. On Windows it is a job object, which
//! keeps every process started inside it. Following parents instead would
//! miss some: a shell that hands its work over exits, and its children then
//! name a parent that no longer exists.
//!
//! A command that ends by itself may leave processes running on purpose, such
//! as a server it started. Only stopping it stops those.

use std::{
    io,
    process::{Child, Command},
};

pub(crate) struct Tree(platform::Tree);

/// Start `command` and hold all it starts.
pub(crate) fn spawn(command: &mut Command) -> io::Result<(Child, Tree)> {
    let (child, tree) = platform::spawn(command)?;
    Ok((child, Tree(tree)))
}

impl Tree {
    /// Hold a process started elsewhere, such as in a terminal.
    pub fn of(pid: u32) -> Self {
        Self(platform::Tree::of(pid))
    }

    /// Stop all of it, including `child`, its first process. The caller then
    /// waits for `child`.
    pub fn stop(&self, child: &mut Child) {
        self.stop_all();
        let _ = child.kill();
    }

    pub fn stop_all(&self) {
        self.0.stop();
    }
}

#[cfg(not(windows))]
mod platform {
    use super::*;
    use std::process::Stdio;

    /// The leader of a process group.
    pub struct Tree(u32);

    pub fn spawn(command: &mut Command) -> io::Result<(Child, Tree)> {
        let child = command.spawn()?;
        let tree = Tree(child.id());
        Ok((child, tree))
    }

    impl Tree {
        pub fn of(pid: u32) -> Self {
            Self(pid)
        }

        pub fn stop(&self) {
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{}", self.0)])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{
        os::windows::{
            io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
            process::CommandExt,
        },
        process::Stdio,
        ptr::null,
    };
    use windows_sys::Win32::System::{
        JobObjects::{AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject},
        Threading::{CREATE_NO_WINDOW, OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE},
    };

    pub enum Tree {
        Job(OwnedHandle),
        /// Windows refused a job, as inside some sandboxes. This is the first
        /// process, whose living descendants can still be found.
        Parent(u32),
    }

    /// The process joins its job right after it starts. Starting it suspended
    /// would close that gap, but a host that dies in between would leave it
    /// suspended for good, with its pipes open. A shell takes far longer to
    /// start anything than this takes.
    pub fn spawn(command: &mut Command) -> io::Result<(Child, Tree)> {
        let child = command.spawn()?;
        let tree = Tree::holding(child.as_raw_handle(), child.id());
        Ok((child, tree))
    }

    impl Tree {
        pub fn of(pid: u32) -> Self {
            // SAFETY: No pointers. A handle it returns is owned here.
            let process =
                owned(unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) });
            process.map_or(Self::Parent(pid), |process| {
                Self::holding(process.as_raw_handle(), pid)
            })
        }

        fn holding(process: RawHandle, pid: u32) -> Self {
            job(process).map_or(Self::Parent(pid), Self::Job)
        }

        pub fn stop(&self) {
            match self {
                // SAFETY: The job is open while `self` is.
                Self::Job(job) => unsafe {
                    TerminateJobObject(job.as_raw_handle(), 1);
                },
                Self::Parent(pid) => {
                    let _ = Command::new("taskkill")
                        .args(["/T", "/F", "/PID", &pid.to_string()])
                        .creation_flags(CREATE_NO_WINDOW)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
        }
    }

    /// A job that holds `process`. Closing it stops nothing.
    fn job(process: RawHandle) -> io::Result<OwnedHandle> {
        // SAFETY: Both handles are open during the calls, and the job's
        // optional attributes and name are left out.
        unsafe {
            let job = owned(CreateJobObjectW(null(), null()))?;
            if AssignProcessToJobObject(job.as_raw_handle(), process) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }
    }

    /// Own a handle Windows just returned, or its error.
    fn owned(handle: RawHandle) -> io::Result<OwnedHandle> {
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: The handle is valid, and nothing else closes it.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}
