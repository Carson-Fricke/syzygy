//! One sandboxed, local-only CEF host. The only control channel is the pair
//! of inherited pipes: a JSON command per line on stdin and a JSON event per
//! line on stdout. Web content receives no bindings or debugging port.
//!
//! CEF's bootstrap executable loads this library and calls `RunConsoleMain`
//! in the browser process and in each sandboxed child process.
#![cfg(windows)]

mod handlers;
mod input;
mod surface;
mod tab;

use cef::*;
use serde_json::{Map, Value as Json, json};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ffi::{c_char, c_int, c_void},
    io::{BufRead, Write},
    rc::Rc,
};
use tab::Tab;
use windows::Win32::Foundation::HWND;

/// Tabs live on CEF's UI thread. Handlers carry an id and look their tab up
/// here, so a callback on any other thread finds nothing.
#[derive(Default)]
struct Host {
    tabs: RefCell<BTreeMap<i32, Rc<Tab>>>,
    quitting: Cell<bool>,
    /// Ask CEF for shared textures. Otherwise it paints on the CPU.
    gpu: Cell<bool>,
}

thread_local! {
    static HOST: Host = Host::default();
}

fn tabs() -> Vec<Rc<Tab>> {
    HOST.try_with(|host| host.tabs.borrow().values().cloned().collect())
        .unwrap_or_default()
}

pub(crate) fn tab(id: i32) -> Option<Rc<Tab>> {
    HOST.try_with(|host| host.tabs.borrow().get(&id).cloned())
        .ok()?
}

pub(crate) fn tab_for(window: HWND) -> Option<Rc<Tab>> {
    tabs().into_iter().find(|tab| tab.window() == window)
}

/// Drop a closed tab. True when it was the last one and the host is exiting.
pub(crate) fn forget(id: i32) -> bool {
    HOST.with(|host| {
        // Release the map before the tab, whose window may still get messages.
        let closed = host.tabs.borrow_mut().remove(&id);
        drop(closed);
        host.quitting.get() && host.tabs.borrow().is_empty()
    })
}

/// Report one event. A reply to a command carries that command's `request`.
pub(crate) fn send(id: i32, event: &str, data: &str, request: i32) {
    let mut message = json!({"id": id, "event": event, "data": data});
    if request != 0 {
        message["request"] = request.into();
    }
    // The app closing its end of the pipe ends the host through stdin.
    let _ = writeln!(std::io::stdout(), "{message}");
}

/// The only addresses a tab may show.
pub(crate) fn allowed(url: &str) -> bool {
    url == "about:blank" || url.starts_with("https://") || url.starts_with("http://")
}

pub(crate) fn text<'a>(args: &'a Map<String, Json>, key: &str) -> &'a str {
    args.get(key).and_then(Json::as_str).unwrap_or_default()
}

pub(crate) fn int(args: &Map<String, Json>, key: &str) -> i32 {
    args.get(key)
        .and_then(Json::as_i64)
        .and_then(|value| value.try_into().ok())
        .unwrap_or_default()
}

/// `text` cut to at most `limit` bytes.
pub(crate) fn clip(text: &str, limit: usize) -> &str {
    &text[..text.floor_char_boundary(limit)]
}

/// Run one command line on the UI thread. An empty line means stdin closed.
fn run(line: &str) {
    if line.is_empty() {
        HOST.with(|host| host.quitting.set(true));
        let open = tabs();
        if open.is_empty() {
            quit_message_loop();
        }
        for tab in open {
            tab.close();
        }
        return;
    }
    let Ok(Json::Object(args)) = serde_json::from_str(line) else {
        return;
    };
    let (id, request) = (int(&args, "id"), int(&args, "request"));
    match tab(id) {
        Some(tab) => tab.command(&args),
        None if text(&args, "op") == "open" => {
            match Tab::open(id, &args, HOST.with(|host| host.gpu.get())) {
                Some(tab) => {
                    HOST.with(|host| host.tabs.borrow_mut().insert(id, tab));
                }
                None => send(id, "error", "Could not initialize the browser surface", 0),
            }
        }
        None if request != 0 => send(id, "error", "Unknown browser tab", request),
        None => {}
    }
}

wrap_task! {
    struct Command {
        line: String,
    }

    impl Task {
        fn execute(&self) {
            run(&self.line);
        }
    }
}

fn post(line: String) {
    post_task(ThreadId::UI, Some(&mut Command::new(line)));
}

/// The entry point CEF's console bootstrap calls with its sandbox.
#[unsafe(no_mangle)]
pub extern "C" fn RunConsoleMain(
    _argc: c_int,
    _argv: *mut *mut c_char,
    sandbox: *mut c_void,
    _version: *mut c_void,
) -> c_int {
    // Select the versioned API before any other CEF call.
    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);
    let args = args::Args::new();
    let code = execute_process(Some(args.as_main_args()), None, sandbox.cast());
    if code >= 0 {
        return code;
    }
    if sandbox.is_null() {
        return 2;
    }
    let settings = Settings {
        windowless_rendering_enabled: 1,
        command_line_args_disabled: 1,
        log_severity: LogSeverity::ERROR,
        ..Default::default()
    };
    if initialize(
        Some(args.as_main_args()),
        Some(&settings),
        None,
        sandbox.cast(),
    ) != 1
    {
        return 3;
    }
    input::register();
    HOST.with(|host| {
        host.gpu
            .set(std::env::var_os("SYZYGY_CEF_SOFTWARE").is_none())
    });
    send(0, "ready", "", 0);
    let input = std::thread::spawn(|| {
        let lines = std::io::stdin().lock().lines().map_while(Result::ok);
        lines.filter(|line| !line.is_empty()).for_each(post);
        post(String::new());
    });
    run_message_loop();
    let _ = input.join();
    shutdown();
    0
}
