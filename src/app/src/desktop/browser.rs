//! Browser tabs share the workspace layout. CEF owns input and presentation.
mod automation;
mod links;
mod preview;
#[cfg(all(test, feature = "desktop-tests"))]
#[path = "../../tests/unit/browser.rs"]
mod tests;
mod transport;
use super::{
    layout::{Axis, Placement},
    view::{MUTED, label, row, stack},
    workspace::button,
    *,
};
use gpui_component::{IconName, Sizable, WindowExt, button::ButtonVariants, input::Input};
use runtime::engine::ToolError;
use serde_json::json;
use std::{sync::OnceLock, time::Duration};
use syzygy_local_tools::web::http_url;
use transport::{Connection, Geometry, Message};

use syzygy_local_tools::web::{BrowserRequest, BrowserResult, BrowserTab, PageAction};

enum Response {
    Local(BrowserResult),
    Native(String),
}

type Reply = mpsc::SyncSender<std::result::Result<Response, String>>;
const TIMEOUT: Duration = Duration::from_secs(25);
static WINDOW: OnceLock<async_channel::Sender<Incoming>> = OnceLock::new();

enum Incoming {
    Tool {
        chat: String,
        args: BrowserRequest,
        reply: Reply,
    },
    Event(transport::Event),
    Refresh(String),
    Stopped(String),
}

pub(crate) fn call(
    chat: &str,
    args: &BrowserRequest,
) -> std::result::Result<BrowserResult, ToolError> {
    let (reply, rx) = mpsc::sync_channel(1);
    WINDOW
        .get()
        .ok_or("Open Syzygy Desktop to use the browser")?
        .send_blocking(Incoming::Tool {
            chat: chat.to_owned(),
            args: args.clone(),
            reply,
        })
        .map_err(|_| "Desktop closed")?;
    let data = rx
        .recv_timeout(TIMEOUT)
        .map_err(|_| "Browser unavailable or timed out")??;
    match data {
        Response::Local(result) => Ok(result),
        Response::Native(raw) => automation::output(args, raw),
    }
}

fn address(text: &str) -> std::result::Result<String, String> {
    let trimmed = text.trim();
    let local = trimmed
        .split([':', '/'])
        .next()
        .is_some_and(|host| host == "localhost" || host.parse::<std::net::Ipv4Addr>().is_ok())
        || trimmed.starts_with("[::1]");
    let url = if trimmed.contains("://") {
        trimmed.to_owned()
    } else if local {
        format!("http://{trimmed}")
    } else {
        format!("https://{trimmed}")
    };
    http_url(&url)
        .map(|url| url.to_string())
        .map_err(|e| e.message)
}

pub(super) struct Host {
    events: async_channel::Sender<Incoming>,
    connection: Option<Rc<Connection>>,
}
impl Host {
    pub fn connect(window: &mut Window, cx: &mut Context<Desktop>) -> Self {
        let (events, rx) = async_channel::unbounded();
        let _ = WINDOW.set(events.clone());
        let shutdown = events.clone();
        cx.on_release(move |_, _| {
            shutdown.close();
        })
        .detach();
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(msg) = rx.recv().await {
                if this
                    .update_in(cx, |desktop, w, cx| desktop.browser_event(msg, w, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        Self {
            events,
            connection: None,
        }
    }
}

pub(super) struct Location {
    url: String,
    preview: Option<preview::Preview>,
}

impl From<String> for Location {
    fn from(url: String) -> Self {
        Self { url, preview: None }
    }
}

pub(super) struct Pane {
    id: Id,
    /// Until opened beside the chat, a snippet lives above this tab's composer.
    embedded_in: Option<Id>,
    pub title: String,
    pub url: String,
    preview: Option<preview::Preview>,
    address: Entity<InputState>,
    _subscription: Subscription,
    connection: Rc<Connection>,
    geometry: Geometry,
    loading: bool,
    started: bool,
    hidden: bool,
    error: Option<String>,
}
impl Pane {
    fn preview_page(&self) -> Option<(String, bool)> {
        let (path, source) = self.preview.as_ref()?.current(&self.url)?;
        let name = path.split(['?', '#']).next().unwrap_or(path);
        Some((
            preview::decode(name).unwrap_or_default().into_owned(),
            source,
        ))
    }

    fn send(&self, value: Value) {
        let _ = self.connection.send.send(Message::Command(value, None));
    }
    pub fn focus_address(&self, window: &mut Window, cx: &mut Context<Desktop>) {
        if self.preview_page().is_some() {
            self.send(json!({"op":"focus","id":self.id}));
            return;
        }
        take_keyboard(window);
        self.address.update(cx, |input, cx| input.focus(window, cx));
        window.dispatch_action(Box::new(gpui_component::input::SelectAll), cx);
    }
    fn navigate(&mut self, text: &str) {
        match address(text) {
            Ok(url) => {
                self.error = None;
                self.send(json!({"op":"navigate","id":self.id,"url":url}));
                self.send(json!({"op":"focus","id":self.id}));
            }
            Err(e) => self.error = Some(e),
        }
    }
}
impl Drop for Pane {
    fn drop(&mut self) {
        self.send(json!({"op":"close","id":self.id}))
    }
}

/// Bring keystrokes back to the app's window. A page is a native child
/// window. Once it has the keyboard, Windows leaves it there while the app
/// stays active, whatever GPUI has focused.
fn take_keyboard(window: &Window) {
    #[cfg(all(test, feature = "desktop-tests"))]
    tests::TAKEN.with(|taken| taken.set(taken.get() + 1));
    if let Some(hwnd) = handle(window) {
        // SAFETY: this is the live GPUI window, on its owner thread.
        unsafe {
            windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus(hwnd as _);
        }
    }
}

#[cfg(test)]
fn handle(_: &Window) -> Option<isize> {
    // GPUI's virtual window panics if asked for a native handle.
    None
}

#[cfg(not(test))]
fn handle(window: &Window) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

impl Desktop {
    /// The app's own controls are about to be focused.
    pub(super) fn leave_page(&self, window: &Window) {
        if self.browser.connection.is_some() {
            take_keyboard(window);
        }
    }

    /// Any click that reaches the app was outside a page. Listen on the
    /// window, since most controls keep clicks from the elements below.
    pub(super) fn reclaim_keyboard(&self) -> Option<impl IntoElement + use<>> {
        self.browser.connection.is_some().then(|| {
            canvas(
                |_, _, _| (),
                |_, _, window, _| {
                    window.on_mouse_event(|_: &MouseDownEvent, phase, window, _| {
                        if phase == DispatchPhase::Capture {
                            take_keyboard(window)
                        }
                    })
                },
            )
            .absolute()
            .size_0()
        })
    }

    pub(super) fn embedded_browser(&self, owner: Id) -> Option<&Pane> {
        self.tabs
            .values()
            .filter_map(|t| t.browser.as_ref())
            .find(|p| p.embedded_in == Some(owner))
    }

    pub(super) fn remove_embedded(&mut self, owner: Id) {
        if let Some(id) = self.embedded_browser(owner).map(|pane| pane.id) {
            self.tabs.remove(&id);
        }
    }

    fn detach_preview(&mut self, id: Id, w: &mut Window, cx: &mut Context<Self>) {
        let Some(owner) = self
            .tabs
            .get_mut(&id)
            .and_then(|t| t.browser.as_mut())
            .and_then(|pane| pane.embedded_in.take())
        else {
            return;
        };
        let (at, placement) = self.browser_placement(owner);
        self.layout.dock(id, at, placement);
        self.open_tab(id, w, cx);
    }

    pub(super) fn new_browser(&mut self, at: Id, w: &mut Window, cx: &mut Context<Self>) {
        self.open_beside_chat(at, "about:blank".to_owned(), w, cx);
    }
    fn open_beside_chat(
        &mut self,
        at: Id,
        location: impl Into<Location>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Id {
        let (at, placement) = self.browser_placement(at);
        self.open_browser(at, location, placement, w, cx)
    }

    fn browser_placement(&self, owner: Id) -> (Id, Placement) {
        let chat = self.tabs[&owner].page.index;
        std::iter::once(owner)
            .chain(self.layout.visible())
            .find(|id| {
                let tab = &self.tabs[id];
                tab.page.index == chat && tab.is_browser()
            })
            .map_or((owner, Placement::Edge(Axis::Across, false)), |id| {
                (id, Placement::InGroup)
            })
    }
    pub(super) fn open_browser(
        &mut self,
        at: Id,
        location: impl Into<Location>,
        placement: Placement,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Id {
        let id = self.make_browser(at, location.into(), None, w, cx);
        self.layout.dock(id, at, placement);
        self.open_tab(id, w, cx);
        id
    }

    fn make_browser(
        &mut self,
        at: Id,
        location: Location,
        embedded_in: Option<Id>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Id {
        let Location { url, preview } = location;
        let id = self.make_tab(self.tabs[&at].page.index.into(), w, cx);
        let address = cx.new(|cx| InputState::new(w, cx).placeholder("Enter a URL"));
        let subscription = cx.subscribe_in(
            &address,
            w,
            move |this, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && let Some(pane) = this.tabs.get_mut(&id).and_then(|t| t.browser.as_mut())
                {
                    pane.navigate(input.read(cx).value().as_ref());
                    cx.notify();
                }
            },
        );
        let connection = self
            .browser
            .connection
            .get_or_insert_with(|| Rc::new(Connection::start(self.browser.events.clone())))
            .clone();
        let mut pane = Pane {
            id,
            embedded_in,
            title: "Browser".into(),
            // Splits and same-site popups share the originating preview.
            preview: preview.or_else(|| {
                self.tabs[&at]
                    .browser
                    .as_ref()
                    .and_then(|p| p.preview.as_ref())
                    .filter(|p| url.starts_with(&p.base))
                    .cloned()
            }),
            url,
            address,
            _subscription: subscription,
            connection,
            geometry: Geometry::default(),
            loading: true,
            started: false,
            hidden: false,
            error: None,
        };
        if let Some(host) = handle(w) {
            pane.send(json!({"id":id,"op":"open","url":pane.url,"host":host.to_string()}));
        } else {
            pane.error = Some("A native Windows window is required".into());
        }
        self.tabs.get_mut(&id).unwrap().browser = Some(pane);
        id
    }

    fn browser_event(&mut self, msg: Incoming, w: &mut Window, cx: &mut Context<Self>) {
        match msg {
            Incoming::Refresh(base) => {
                for pane in self.tabs.values().filter_map(|tab| tab.browser.as_ref()) {
                    if pane.url.starts_with(&base) {
                        pane.send(json!({"op":"reload","id":pane.id}));
                    }
                }
            }
            Incoming::Tool { chat, args, reply } => {
                match self.browser_tool(&chat, &args, reply.clone(), w, cx) {
                    Ok(None) => {}
                    Ok(Some(value)) => {
                        let _ = reply.send(Ok(Response::Local(value)));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
            Incoming::Stopped(reason) => {
                self.browser.connection = None;
                for tab in self.tabs.values_mut() {
                    if let Some(pane) = &mut tab.browser {
                        pane.error = Some(reason.clone());
                        pane.loading = false;
                        pane.started = false;
                    }
                }
                cx.notify()
            }
            Incoming::Event(event) => {
                let id = event.id;
                let Some(pane) = self.tabs.get_mut(&id).and_then(|tab| tab.browser.as_mut()) else {
                    return;
                };
                let data = event.data;
                let owner = pane.embedded_in.unwrap_or(id);
                match event.event.as_str() {
                    "created" => pane.started = true,
                    "url" => {
                        let previous = std::mem::replace(&mut pane.url, data);
                        pane.address.update(cx, |input, cx| {
                            let current = input.value().to_string();
                            if pane.url != "about:blank"
                                && (current.is_empty()
                                    || current == previous
                                    || !input.focus_handle(cx).is_focused(w))
                            {
                                input.set_value(pane.url.clone(), w, cx);
                            }
                        });
                    }
                    "title" => {
                        pane.title = if let Some((name, _)) = pane.preview_page() {
                            name
                        } else if data.is_empty() || data == "about:blank" {
                            "Browser".into()
                        } else {
                            data
                        }
                    }
                    "loading" => {
                        pane.loading = true;
                        pane.error = None;
                    }
                    "loaded" => pane.loading = false,
                    "error" => {
                        pane.error = Some(data);
                        pane.loading = false;
                    }
                    "popup" => {
                        self.open_browser(owner, data, Placement::InGroup, w, cx);
                    }
                    "focus" => self.focus_tab(owner, cx),
                    "shortcut" => match data.as_str() {
                        "L" => pane.focus_address(w, cx),
                        "R" => pane.send(json!({"id":id,"op":"reload"})),
                        "W" => self.close_tab(id, w, cx),
                        "T" => self.new_browser(owner, w, cx),
                        _ => (),
                    },
                    "closed" => self.close_tab(id, w, cx),
                    _ => return,
                }
                cx.notify()
            }
        }
    }

    fn browser_tool(
        &mut self,
        chat: &str,
        args: &BrowserRequest,
        reply: Reply,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> std::result::Result<Option<BrowserResult>, String> {
        let index = self
            .chats
            .iter()
            .position(|c| c.id == chat && !c.removed)
            .ok_or("Chat unavailable")?;
        if let BrowserRequest::Open(url) = args {
            let at = self
                .layout
                .visible()
                .into_iter()
                .chain(self.layout.ids())
                .find(|id| self.tabs[id].page.index == index)
                .ok_or("Open this chat in a pane first")?;
            let id = self.open_beside_chat(at, url.to_string(), w, cx);
            return Ok(Some(BrowserResult::Opening(id)));
        }
        let mut tabs = self
            .tabs
            .values()
            .filter(|t| t.page.index == index)
            .filter_map(|t| t.browser.as_ref());
        let BrowserRequest::Tab { id, action } = args else {
            let rows = tabs
                .map(|p| BrowserTab {
                    tab: p.id,
                    url: p.url.clone(),
                    title: p.title.clone(),
                    loading: p.loading,
                    error: p.error.clone(),
                })
                .collect();
            return Ok(Some(BrowserResult::Tabs(rows)));
        };
        let id = *id;
        let pane = tabs
            .find(|p| p.id == id)
            .ok_or("No such browser tab in this chat")?;
        if matches!(action, PageAction::Close) {
            self.close_tab(id, w, cx);
            return Ok(Some(BrowserResult::Closed));
        }
        if !pane.started {
            return Err(pane
                .error
                .clone()
                .unwrap_or_else(|| "Browser is starting.".into()));
        }
        let command = automation::command(action, id)?;
        pane.connection
            .send
            .send(Message::Command(command, Some(reply)))
            .map_err(|_| "Browser closed")?;
        Ok(None)
    }

    pub(super) fn sync_browsers(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.browser.connection.is_none() {
            return;
        }
        let covered = self.settings_page.open
            || self.editing
            || self.searching
            || self.panel.is_some()
            || cx.has_active_drag()
            || w.has_active_dialog(cx);
        for (&id, tab) in &mut self.tabs {
            if let Some(pane) = &mut tab.browser {
                pane.hidden = covered || !self.mounted.contains(&pane.embedded_in.unwrap_or(id));
                if pane.hidden || !pane.started {
                    pane.geometry.place(&pane.connection, id, None)
                }
            }
        }
    }

    pub(super) fn browser_pane(&self, pane: &Pane, cx: &mut Context<Self>) -> Div {
        let id = pane.id;
        let connection = pane.connection.clone();
        let geometry = pane.geometry.clone();
        let nav = |op: &'static str, icon, hint| {
            button(op, icon, hint).on_click(cx.listener(move |this, _, _, _| {
                if let Some(pane) = this.tabs.get(&id).and_then(|t| t.browser.as_ref()) {
                    pane.send(json!({"op":op,"id":id}))
                }
            }))
        };
        let bar = row()
            .w_full()
            .gap_1()
            .px_2()
            .py_1()
            .flex_none()
            .child(nav("back", IconName::ArrowLeft, "Back"))
            .child(nav("forward", IconName::ArrowRight, "Forward"))
            .child(if pane.loading {
                nav("stop", IconName::Close, "Stop")
            } else {
                nav("reload", IconName::Redo, "Reload")
            });
        let bar = if let Some((name, source)) = pane.preview_page() {
            bar.child(label(name, MUTED).flex_1().min_w_0().truncate())
                .child(
                    motion::Button::new("toggle-source")
                        .ghost()
                        .small()
                        .label(if source {
                            "Show preview"
                        } else {
                            "View source"
                        })
                        .on_click(cx.listener(move |this, _, _, _| {
                            if let Some(pane) =
                                this.tabs.get(&id).and_then(|tab| tab.browser.as_ref())
                                && let Some(url) =
                                    pane.preview.as_ref().and_then(|p| p.toggle(&pane.url))
                            {
                                pane.send(json!({"op":"navigate","id":id,"url":url}));
                            }
                        })),
                )
        } else {
            bar.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&pane.address).small()),
            )
        };
        let bar = bar.when(pane.embedded_in.is_some(), |bar| {
            bar.child(
                button("detach", IconName::PanelRight, "Open beside chat")
                    .on_click(cx.listener(move |this, _, w, cx| this.detach_preview(id, w, cx))),
            )
            .child(
                button("close-preview", IconName::Close, "Close preview")
                    .on_click(cx.listener(move |this, _, w, cx| this.close_tab(id, w, cx))),
            )
        });
        let page = stack().size_full().min_h_0().child(bar);
        if !pane.started {
            return page.child(div().p_4().child(label(
                pane.error.clone().unwrap_or_else(|| {
                    "Starting browser… First use may download CEF Minimal (173 MiB).".into()
                }),
                MUTED,
            )));
        }
        let visible = !pane.hidden;
        page.children(pane.error.clone().map(|e| label(e, MUTED).px_2()))
            .child(
                div().flex_1().min_h_0().mx(px(5.)).mb(px(5.)).child(
                    canvas(
                        |_, _, _| (),
                        move |bounds, _, w, _| {
                            if visible {
                                let scale = w.scale_factor();
                                let physical = |p: Pixels| (f32::from(p) * scale).round() as i32;
                                let rect = [
                                    physical(bounds.origin.x),
                                    physical(bounds.origin.y),
                                    physical(bounds.size.width),
                                    physical(bounds.size.height),
                                    (scale * 1000.).round() as i32,
                                ];
                                geometry.place(
                                    &connection,
                                    id,
                                    (rect[2] > 0 && rect[3] > 0).then_some(rect),
                                )
                            }
                        },
                    )
                    .size_full(),
                ),
            )
    }
}
