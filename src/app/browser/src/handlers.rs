//! CEF's callbacks for one tab. Each handler carries the tab's id and finds
//! the tab on the UI thread, where CEF makes every call implemented here.
use crate::{allowed, clip, send, surface::Paint, tab};
use cef::*;
use std::os::raw::c_int;
use windows::Win32::{
    Foundation::{HANDLE, POINT},
    Graphics::Gdi::ClientToScreen,
    UI::WindowsAndMessaging::{HCURSOR, SetCursor},
};

/// The client of the tab `id`.
pub(crate) fn client(id: i32) -> Client {
    TabClient::new(
        Render::new(id),
        LifeSpan::new(id),
        Shown::new(id),
        Navigation::new(id),
        Loading::new(id),
    )
}

/// Receives DevTools results and events for the tab `id`.
pub(crate) fn observer(id: i32) -> DevToolsMessageObserver {
    DevTools::new(id)
}

fn string(value: Option<&CefString>) -> String {
    value.map(CefString::to_string).unwrap_or_default()
}

fn main(frame: Option<&mut Frame>) -> bool {
    frame.is_some_and(|frame| frame.is_main() != 0)
}

wrap_client! {
    struct TabClient {
        render: RenderHandler,
        life_span: LifeSpanHandler,
        display: DisplayHandler,
        request: RequestHandler,
        load: LoadHandler,
    }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(self.render.clone())
        }

        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(self.life_span.clone())
        }

        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(self.display.clone())
        }

        fn request_handler(&self) -> Option<RequestHandler> {
            Some(self.request.clone())
        }

        fn load_handler(&self) -> Option<LoadHandler> {
            Some(self.load.clone())
        }
    }
}

wrap_life_span_handler! {
    struct LifeSpan {
        id: i32,
    }

    impl LifeSpanHandler {
        fn on_after_created(&self, browser: Option<&mut Browser>) {
            if let (Some(tab), Some(browser)) = (tab(self.id), browser) {
                tab.created(browser);
            }
        }

        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            if let Some(tab) = tab(self.id) {
                tab.closed();
            }
        }

        /// A page never opens a window itself. The app decides what a click
        /// on a link to a new window does.
        fn on_before_popup(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _popup_id: c_int,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            _target_disposition: WindowOpenDisposition,
            user_gesture: c_int,
            _popup_features: Option<&PopupFeatures>,
            _window_info: Option<&mut WindowInfo>,
            _client: Option<&mut Option<Client>>,
            _settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut c_int>,
        ) -> c_int {
            let target = string(target_url);
            if user_gesture != 0 && allowed(&target) {
                send(self.id, "popup", &target, 0);
            }
            1
        }
    }
}

wrap_request_handler! {
    struct Navigation {
        id: i32,
    }

    impl RequestHandler {
        /// Cancel a main frame navigation to any address a tab may not show.
        fn on_before_browse(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _user_gesture: c_int,
            _is_redirect: c_int,
        ) -> c_int {
            let url = request.map(|request| CefString::from(&request.url()).to_string());
            (main(frame) && !allowed(&url.unwrap_or_default())).into()
        }
    }
}

wrap_load_handler! {
    struct Loading {
        id: i32,
    }

    impl LoadHandler {
        fn on_loading_state_change(
            &self,
            _browser: Option<&mut Browser>,
            is_loading: c_int,
            _can_go_back: c_int,
            _can_go_forward: c_int,
        ) {
            if let Some(tab) = tab(self.id) {
                let event = if is_loading != 0 { "loading" } else { "loaded" };
                send(self.id, event, &tab.url(), 0);
            }
        }

        fn on_load_error(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            error_code: Errorcode,
            error_text: Option<&CefString>,
            _failed_url: Option<&CefString>,
        ) {
            if main(frame) && error_code != Errorcode::ABORTED {
                send(self.id, "error", &string(error_text), 0);
            }
        }
    }
}

wrap_display_handler! {
    struct Shown {
        id: i32,
    }

    impl DisplayHandler {
        fn on_address_change(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            url: Option<&CefString>,
        ) {
            if let Some(tab) = tab(self.id)
                && main(frame)
            {
                tab.navigated(&string(url));
            }
        }

        fn on_title_change(&self, _browser: Option<&mut Browser>, title: Option<&CefString>) {
            send(self.id, "title", clip(&string(title), 512), 0);
        }

        /// Keep console output for automation, and out of CEF's log.
        fn on_console_message(
            &self,
            _browser: Option<&mut Browser>,
            _level: LogSeverity,
            message: Option<&CefString>,
            _source: Option<&CefString>,
            _line: c_int,
        ) -> c_int {
            if let Some(tab) = tab(self.id) {
                tab.logged(&string(message));
            }
            1
        }

        fn on_cursor_change(
            &self,
            _browser: Option<&mut Browser>,
            cursor: CursorHandle,
            _type_: CursorType,
            _custom_cursor_info: Option<&CursorInfo>,
        ) -> c_int {
            if let Some(tab) = tab(self.id) {
                let cursor = HCURSOR(cursor.cast());
                tab.cursor.set(cursor);
                if tab.tracking.get() {
                    // SAFETY: CEF owns the cursor and keeps it valid while shown.
                    unsafe { SetCursor(Some(cursor)) };
                }
            }
            1
        }
    }
}

wrap_render_handler! {
    struct Render {
        id: i32,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let (Some(tab), Some(rect)) = (tab(self.id), rect) {
                let (width, height) = tab.view();
                *rect = Rect { x: 0, y: 0, width, height };
            }
        }

        fn screen_info(
            &self,
            _browser: Option<&mut Browser>,
            screen_info: Option<&mut ScreenInfo>,
        ) -> c_int {
            let (Some(tab), Some(info)) = (tab(self.id), screen_info) else {
                return 0;
            };
            let (width, height) = tab.view();
            info.device_scale_factor = tab.scale();
            info.rect = Rect { x: 0, y: 0, width, height };
            info.available_rect = info.rect.clone();
            1
        }

        fn screen_point(
            &self,
            _browser: Option<&mut Browser>,
            view_x: c_int,
            view_y: c_int,
            screen_x: Option<&mut c_int>,
            screen_y: Option<&mut c_int>,
        ) -> c_int {
            let (Some(tab), Some(screen_x), Some(screen_y)) = (tab(self.id), screen_x, screen_y)
            else {
                return 0;
            };
            let pixels = |dip: c_int| (dip as f32 * tab.scale()) as i32;
            let mut point = POINT { x: pixels(view_x), y: pixels(view_y) };
            // SAFETY: `point` is a valid in-out parameter.
            let _ = unsafe { ClientToScreen(tab.window(), &mut point) };
            (*screen_x, *screen_y) = (point.x, point.y);
            1
        }

        fn on_popup_size(&self, _browser: Option<&mut Browser>, rect: Option<&Rect>) {
            if let (Some(tab), Some(rect)) = (tab(self.id), rect) {
                tab.place_popup(rect.x, rect.y);
            }
        }

        fn on_popup_show(&self, _browser: Option<&mut Browser>, show: c_int) {
            if let Some(tab) = tab(self.id)
                && show == 0
            {
                tab.clear_popup();
            }
        }

        fn on_accelerated_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            info: Option<&AcceleratedPaintInfo>,
        ) {
            if let (Some(tab), Some(info)) = (tab(self.id), info) {
                let texture = HANDLE(info.shared_texture_handle);
                tab.paint(type_ == PaintElementType::POPUP, Paint::Shared(texture));
            }
        }

        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            buffer: *const u8,
            width: c_int,
            height: c_int,
        ) {
            if let (Some(tab), Ok(width), Ok(height)) =
                (tab(self.id), width.try_into(), height.try_into())
            {
                let pixels = Paint::Pixels(buffer, width, height);
                tab.paint(type_ == PaintElementType::POPUP, pixels);
            }
        }
    }
}

wrap_dev_tools_message_observer! {
    struct DevTools {
        id: i32,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_method_result(
            &self,
            _browser: Option<&mut Browser>,
            message_id: c_int,
            success: c_int,
            result: Option<&[u8]>,
        ) {
            if let Some(tab) = tab(self.id) {
                tab.answered(message_id, success != 0, result.unwrap_or_default());
            }
        }

        fn on_dev_tools_event(
            &self,
            _browser: Option<&mut Browser>,
            method: Option<&CefString>,
            params: Option<&[u8]>,
        ) {
            if let Some(tab) = tab(self.id)
                && string(method) == "Network.responseReceived"
            {
                tab.responded(params.unwrap_or_default());
            }
        }
    }
}
