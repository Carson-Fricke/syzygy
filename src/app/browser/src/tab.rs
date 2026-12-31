//! One browser tab: its child window, private CEF browser and commands.
//!
//! CEF and Windows call back into a tab while it is calling them, so state
//! sits in cells and no borrow is held across such a call.
use crate::{
    allowed, clip, forget, handlers, input, int, send,
    surface::{Paint, Surface},
    text,
};
use cef::*;
use serde_json::{Map, Value as Json};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    ffi::c_void,
    rc::Rc,
};
use windows::Win32::{
    Foundation::HWND,
    UI::{
        Input::KeyboardAndMouse::SetFocus,
        WindowsAndMessaging::{
            HCURSOR, HWND_TOP, IDC_ARROW, IsWindow, LoadCursorW, SW_HIDE, SWP_NOACTIVATE,
            SWP_SHOWWINDOW, SetWindowPos, ShowWindow,
        },
    },
};

/// How many console messages and network responses a tab remembers.
const LOG: usize = 64;
const LINE: usize = 512;
const LARGEST_REPLY: usize = 32 * 1024 * 1024;

pub(crate) struct Tab {
    pub id: i32,
    window: Cell<HWND>,
    surface: RefCell<Surface>,
    browser: RefCell<Option<Browser>>,
    observer: RefCell<Option<Registration>>,
    /// DevTools messages awaiting a result, and the request each answers.
    requests: RefCell<HashMap<i32, i32>>,
    console: RefCell<VecDeque<String>>,
    network: RefCell<VecDeque<String>>,
    url: RefCell<String>,
    /// Position and size in the parent window, in pixels.
    bounds: Cell<[i32; 4]>,
    scale: Cell<f32>,
    visible: Cell<bool>,
    closing: Cell<bool>,
    painted: Cell<bool>,
    pub tracking: Cell<bool>,
    pub cursor: Cell<HCURSOR>,
}

fn remember(log: &RefCell<VecDeque<String>>, entry: String) {
    let mut log = log.borrow_mut();
    if log.len() == LOG {
        log.pop_front();
    }
    log.push_back(entry);
}

impl Tab {
    /// A tab inside the window `host` names, loading `url`.
    pub fn open(id: i32, args: &Map<String, Json>, gpu: bool) -> Option<Rc<Self>> {
        let parent = HWND(text(args, "host").parse::<usize>().ok()? as *mut c_void);
        let url = text(args, "url");
        // SAFETY: IsWindow accepts any value.
        if !unsafe { IsWindow(Some(parent)) }.as_bool() || !allowed(url) {
            return None;
        }
        let window = input::create(parent)?;
        let Some(surface) = Surface::new(window) else {
            input::destroy(window);
            return None;
        };
        let tab = Rc::new(Self {
            id,
            window: Cell::new(window),
            surface: RefCell::new(surface),
            browser: Default::default(),
            observer: Default::default(),
            requests: Default::default(),
            console: Default::default(),
            network: Default::default(),
            url: RefCell::new(url.to_owned()),
            bounds: Cell::new([0, 0, 1024, 720]),
            scale: Cell::new(1.0),
            visible: Cell::new(false),
            closing: Cell::new(false),
            painted: Cell::new(false),
            tracking: Cell::new(false),
            // SAFETY: loading a system cursor has no preconditions.
            cursor: Cell::new(unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default()),
        });
        let info = WindowInfo {
            shared_texture_enabled: gpu.into(),
            ..WindowInfo::default().set_as_windowless(sys::HWND(window.0.cast()))
        };
        let settings = BrowserSettings {
            windowless_frame_rate: 120,
            background_color: 0xFF1F_2023,
            ..Default::default()
        };
        // Private, in-memory storage per tab. No import from a user's browser.
        let mut context =
            request_context_create_context(Some(&RequestContextSettings::default()), None);
        let created = browser_host_create_browser(
            Some(&info),
            Some(&mut handlers::client(id)),
            Some(&url.into()),
            Some(&settings),
            None,
            context.as_mut(),
        );
        (created == 1).then_some(tab)
    }

    pub fn window(&self) -> HWND {
        self.window.get()
    }

    fn browser(&self) -> Option<Browser> {
        self.browser.borrow().clone()
    }

    /// The browser's host, once CEF has created the browser.
    pub fn host(&self) -> Option<BrowserHost> {
        self.browser()?.host()
    }

    pub fn scale(&self) -> f32 {
        self.scale.get()
    }

    /// Pixels as the page's device-independent pixels.
    pub fn dip(&self, pixels: i32) -> i32 {
        (pixels as f32 / self.scale()).round() as i32
    }

    /// The page's size in device-independent pixels.
    pub fn view(&self) -> (i32, i32) {
        let [_, _, width, height] = self.bounds.get();
        (self.dip(width).max(1), self.dip(height).max(1))
    }

    pub fn url(&self) -> String {
        self.url.borrow().clone()
    }

    pub fn close(&self) {
        self.closing.set(true);
        // SAFETY: hiding a window we own, or a null one, is harmless.
        let _ = unsafe { ShowWindow(self.window(), SW_HIDE) };
        if let Some(host) = self.host() {
            host.close_browser(1);
        }
    }

    fn destroy_window(&self) {
        input::destroy(self.window.replace(HWND::default()));
    }

    pub fn created(&self, browser: &Browser) {
        self.browser.replace(Some(browser.clone()));
        if self.closing.get() {
            return self.close();
        }
        let Some(host) = browser.host() else { return };
        let observer = host.add_dev_tools_message_observer(Some(&mut handlers::observer(self.id)));
        self.observer.replace(observer);
        host.execute_dev_tools_method(0, Some(&"Network.enable".into()), None);
        host.was_hidden((!self.visible.get()).into());
        host.was_resized();
        send(self.id, "created", "", 0);
    }

    pub fn closed(&self) {
        self.observer.take();
        self.browser.take();
        self.destroy_window();
        let last = forget(self.id);
        send(self.id, "closed", "", 0);
        if last {
            quit_message_loop();
        }
    }

    pub fn navigated(&self, url: &str) {
        self.url.replace(url.to_owned());
        send(self.id, "url", url, 0);
    }

    pub fn logged(&self, message: &str) {
        remember(&self.console, clip(message, LINE).to_owned());
    }

    /// Record the status and address, without its query, of a response.
    pub fn responded(&self, event: &[u8]) {
        let Ok(event) = serde_json::from_slice::<Json>(event) else {
            return;
        };
        let Some(response) = event["response"].as_object() else {
            return;
        };
        let address = text(response, "url").split(['?', '#']).next();
        let entry = format!(
            "{} {}",
            int(response, "status"),
            clip(address.unwrap_or_default(), LINE)
        );
        remember(&self.network, entry);
    }

    /// Answer the request that sent DevTools message `message`.
    pub fn answered(&self, message: i32, success: bool, result: &[u8]) {
        let Some(request) = self.requests.borrow_mut().remove(&message) else {
            return;
        };
        if result.len() > LARGEST_REPLY {
            return send(self.id, "error", "Browser response too large", request);
        }
        let event = if success { "result" } else { "error" };
        send(self.id, event, &String::from_utf8_lossy(result), request);
    }

    pub fn paint(&self, popup: bool, frame: Paint) {
        let shared = matches!(frame, Paint::Shared(_));
        let shown = self.surface.borrow_mut().update(popup, frame);
        if self.painted.replace(true) {
            return;
        }
        match (shown, shared) {
            (false, _) => send(self.id, "error", "GPU surface unavailable", 0),
            (true, true) => send(self.id, "paint", "shared texture", 0),
            (true, false) => send(self.id, "paint", "software", 0),
        }
    }

    /// Where the page's popup widget sits, in device-independent pixels.
    pub fn place_popup(&self, x: i32, y: i32) {
        let pixels = |dip: i32| (dip as f32 * self.scale()) as i32;
        self.surface.borrow_mut().place_popup(pixels(x), pixels(y));
    }

    pub fn clear_popup(&self) {
        self.surface.borrow_mut().clear_popup();
    }

    pub fn command(&self, args: &Map<String, Json>) {
        let (op, request) = (text(args, "op"), int(args, "request"));
        if op == "close" {
            if !self.closing.get() {
                self.close();
            }
            return;
        }
        if self.closing.get() {
            return;
        }
        if op == "bounds" {
            return self.place(args);
        }
        let Some(browser) = self.browser() else {
            return send(
                self.id,
                "error",
                "Browser is starting. Retry shortly.",
                request,
            );
        };
        match op {
            "navigate" if allowed(text(args, "url")) => {
                if let Some(frame) = browser.main_frame() {
                    frame.load_url(Some(&text(args, "url").into()));
                }
            }
            "back" => browser.go_back(),
            "forward" => browser.go_forward(),
            "stop" => browser.stop_load(),
            "reload" => browser.reload(),
            "focus" => {
                // SAFETY: focusing a window we own. It may notify the window procedure.
                let _ = unsafe { SetFocus(Some(self.window())) };
            }
            "console" | "network" => {
                let log = if op == "console" {
                    &self.console
                } else {
                    &self.network
                };
                let lines: String = log
                    .borrow()
                    .iter()
                    .map(|line| format!("{line}\n"))
                    .collect();
                return send(self.id, "result", &lines, request);
            }
            "cdp" => return self.inspect(&browser, args, request),
            _ => return send(self.id, "error", "Unsupported action or address", request),
        }
        if request != 0 {
            send(self.id, "result", "OK", request);
        }
    }

    /// Move, resize, show or hide the tab in its parent window.
    fn place(&self, args: &Map<String, Json>) {
        let show = args.get("visible").and_then(Json::as_bool) == Some(true);
        let host = self.host();
        if show {
            let next = ["x", "y", "w", "h"].map(|key| int(args, key));
            let scale = args.get("scale").and_then(Json::as_f64).unwrap_or_default() as f32;
            let [x, y, width, height] = next;
            if scale <= 0.0 || width < 1 || height < 1 {
                return;
            }
            let rescaled = self.scale.replace(scale) != scale;
            let resized = self.bounds.replace(next)[2..] != next[2..];
            let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
            // SAFETY: placing a window we own.
            let _ =
                unsafe { SetWindowPos(self.window(), Some(HWND_TOP), x, y, width, height, flags) };
            if let Some(host) = &host
                && (rescaled || resized)
            {
                if rescaled {
                    host.notify_screen_info_changed();
                }
                host.was_resized();
            }
        } else {
            // SAFETY: hiding a window we own.
            let _ = unsafe { ShowWindow(self.window(), SW_HIDE) };
        }
        if let Some(host) = &host
            && self.visible.get() != show
        {
            host.was_hidden((!show).into());
        }
        self.visible.set(show);
    }

    /// Run one of the DevTools methods automation needs. Its result arrives
    /// later and answers `request`.
    fn inspect(&self, browser: &Browser, args: &Map<String, Json>, request: i32) {
        let method = text(args, "method");
        if !matches!(method, "Runtime.evaluate" | "Page.captureScreenshot") {
            return send(self.id, "error", "Unsupported method", request);
        }
        let mut params = args
            .get("params")
            .filter(|params| params.is_object())
            .and_then(|params| {
                parse_json(
                    Some(&params.to_string().as_str().into()),
                    JsonParserOptions::RFC,
                )
            })
            .and_then(|params| params.dictionary());
        let message = browser.host().map_or(0, |host| {
            host.execute_dev_tools_method(0, Some(&method.into()), params.as_mut())
        });
        if message == 0 {
            return send(self.id, "error", "DevTools unavailable", request);
        }
        self.requests.borrow_mut().insert(message, request);
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.destroy_window();
    }
}
