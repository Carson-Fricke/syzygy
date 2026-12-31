//! Stdio only. Neither CEF setup nor pipe I/O runs on GPUI's thread.
use super::*;
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
    thread,
    time::Instant,
};

#[derive(serde::Deserialize)]
pub(super) struct Event {
    pub id: Id,
    pub event: String,
    pub data: String,
    pub request: Option<u32>,
}

type Pending = Arc<Mutex<HashMap<u32, (Instant, Reply)>>>;
type Latest = Arc<Mutex<Option<Value>>>;
pub(super) enum Message {
    Command(Value, Option<Reply>),
    Resize(Latest),
}

pub(super) struct Connection {
    pub send: mpsc::Sender<Message>,
}

impl Connection {
    pub fn start(events: async_channel::Sender<Incoming>) -> Self {
        let (send, recv) = mpsc::channel();
        thread::spawn(move || {
            let reason = match serve(&events, recv) {
                Ok(()) => "Browser exited. Open a new tab to restart it.".to_owned(),
                Err(e) => e.to_string(),
            };
            let _ = events.send_blocking(Incoming::Stopped(reason));
        });
        Self { send }
    }
}

fn executable() -> crate::Result<PathBuf> {
    let installed = std::env::current_exe()?.with_file_name("browser.ps1");
    let mut setup = Command::new(
        PathBuf::from(std::env::var_os("SystemRoot").ok_or("Missing Windows system directory")?)
            .join("System32/WindowsPowerShell/v1.0/powershell.exe"),
    );
    setup
        .creation_flags(0x08000000)
        .args(["-NoProfile", "-NonInteractive", "-File"]);
    if installed.is_file() {
        setup.arg(installed);
    } else {
        setup
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/browser.ps1"))
            .arg("-Build");
    }
    let out = setup.output()?;
    if !out.status.success() {
        return Err(format!(
            "Browser setup failed. {}",
            String::from_utf8_lossy(&out.stderr)
                .chars()
                .take(600)
                .collect::<String>()
        )
        .into());
    }
    let path = String::from_utf8(out.stdout)?;
    let exe = PathBuf::from(path.lines().last().ok_or("No browser executable")?.trim());
    if !exe.is_absolute()
        || !exe.is_file()
        || exe.file_name().is_none_or(|n| n != "syzygy-browser.exe")
    {
        return Err("Browser setup returned an invalid path".into());
    }
    Ok(exe)
}

fn serve(
    events: &async_channel::Sender<Incoming>,
    recv: mpsc::Receiver<Message>,
) -> crate::Result<()> {
    let path = executable()?;
    let mut command = Command::new(&path);
    // The web renderer has no use for provider credentials or the chat database.
    command.env_clear();
    for key in [
        "SystemRoot",
        "WINDIR",
        "TEMP",
        "TMP",
        "LOCALAPPDATA",
        "APPDATA",
        "USERPROFILE",
        "ProgramData",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "SystemDrive",
        "SYZYGY_CEF_SOFTWARE",
    ] {
        if let Some(v) = std::env::var_os(key) {
            command.env(key, v);
        }
    }
    let mut child = command
        .current_dir(path.parent().unwrap())
        .creation_flags(0x08000000)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    let pending: Pending = Default::default();
    let sent = pending.clone();
    thread::spawn(move || {
        let mut request = 0;
        for message in recv {
            let value = match message {
                Message::Resize(latest) => {
                    let Some(v) = latest.lock().unwrap().take() else {
                        continue;
                    };
                    v
                }
                Message::Command(mut value, reply) => {
                    if let Some(reply) = reply {
                        request = request % i32::MAX as u32 + 1;
                        value["request"] = json!(request);
                        let mut sent = sent.lock().unwrap();
                        sent.retain(|_, (at, _)| at.elapsed() < TIMEOUT);
                        sent.insert(request, (Instant::now(), reply));
                    }
                    value
                }
            };
            if writeln!(input, "{value}").is_err() {
                break;
            }
        }
    });
    for line in BufReader::new(output)
        .lines()
        .map_while(std::result::Result::ok)
    {
        let Ok(event) = serde_json::from_str::<Event>(&line) else {
            continue;
        };
        if let Some(key) = event.request {
            if let Some((_, reply)) = pending.lock().unwrap().remove(&key) {
                let _ = reply.send(if event.event == "result" {
                    Ok(Response::Native(event.data))
                } else {
                    Err(event.data)
                });
            }
        } else if events.send_blocking(Incoming::Event(event)).is_err() {
            break;
        }
    }
    pending.lock().unwrap().clear();
    let status = child.wait()?;
    if !status.success() {
        return Err(format!("Browser stopped with {status}").into());
    }
    Ok(())
}

/// Post at most one outstanding geometry notification per view, even during
/// startup or a long compositor frame. A newer rectangle supersedes the old.
#[derive(Clone, Default)]
pub(super) struct Geometry {
    last: Rc<std::cell::Cell<Option<[i32; 5]>>>,
    pending: Latest,
}
impl Geometry {
    pub fn place(&self, connection: &Connection, id: Id, next: Option<[i32; 5]>) {
        if self.last.replace(next) == next {
            return;
        }
        let value = if let Some([x, y, w, h, dpi]) = next {
            json!({"op":"bounds","id":id,"visible":true,"x":x,"y":y,"w":w,"h":h,"scale":dpi as f64/1000.})
        } else {
            json!({"op":"bounds","id":id,"visible":false})
        };
        if self.pending.lock().unwrap().replace(value).is_none() {
            let _ = connection.send.send(Message::Resize(self.pending.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn resize_coalesces_while_the_host_is_busy() {
        let (send, rx) = mpsc::channel();
        let host = Connection { send };
        let g = Geometry::default();
        for width in 100..=800 {
            g.place(&host, 3, Some([0, 0, width, 640, 1250]));
        }
        let Message::Resize(latest) = rx.try_recv().unwrap() else {
            panic!()
        };
        let value = latest.lock().unwrap().take().unwrap();
        assert_eq!(value["w"], 800);
        assert_eq!(value["scale"], 1.25);
        assert!(rx.try_recv().is_err());
        g.place(&host, 3, None);
        g.place(&host, 3, None);
        assert_eq!(rx.try_iter().count(), 1);
    }

    #[test]
    #[ignore = "Windows CEF integration, requires the browser build tools"]
    fn native_browser_pipe_round_trip() {
        use windows_sys::Win32::UI::WindowsAndMessaging::*;
        // SAFETY: this test owns the hidden static window and pumps only this thread's messages.
        let window = unsafe {
            CreateWindowExW(
                0,
                windows_sys::w!("STATIC"),
                std::ptr::null(),
                WS_POPUP,
                0,
                0,
                800,
                600,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!window.is_null());
        let (events, rx) = async_channel::unbounded();
        let host = Connection::start(events);
        let wait = |name: &str| {
            let start = Instant::now();
            loop {
                // SAFETY: PeekMessage initializes the MSG before it is dispatched.
                unsafe {
                    let mut msg = std::mem::zeroed();
                    while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                match rx.try_recv() {
                    Ok(Incoming::Event(e)) if e.event == name => break,
                    Ok(Incoming::Event(e)) if e.event == "error" => panic!("{}", e.data),
                    Ok(Incoming::Stopped(e)) => panic!("{e}"),
                    _ => (),
                }
                assert!(
                    start.elapsed() < Duration::from_secs(60),
                    "Waiting for {name}"
                );
                thread::sleep(Duration::from_millis(5));
            }
        };
        wait("ready");
        host.send.send(Message::Command(json!({"id":1,"op":"open","url":"about:blank","host":(window as usize).to_string()}),None)).unwrap();
        wait("created");
        Geometry::default().place(&host, 1, Some([0, 0, 800, 600, 1000]));
        wait("loaded");
        let (reply, answer) = mpsc::sync_channel(1);
        let command = automation::command(&PageAction::Snapshot, 1).unwrap();
        host.send
            .send(Message::Command(command, Some(reply)))
            .unwrap();
        let Response::Native(data) = answer.recv_timeout(TIMEOUT).unwrap().unwrap() else {
            panic!("expected native result")
        };
        let result = automation::output(
            &BrowserRequest::Tab {
                id: 1,
                action: PageAction::Snapshot,
            },
            data,
        )
        .unwrap();
        assert!(
            matches!(result, BrowserResult::Page(ref page) if page["url"] == "about:blank"),
            "{result:?}"
        );
        host.send
            .send(Message::Command(json!({"id":1,"op":"close"}), None))
            .unwrap();
        wait("closed");
        // SAFETY: the host has released the child window and the test owns the parent.
        unsafe {
            DestroyWindow(window);
        }
    }
}
