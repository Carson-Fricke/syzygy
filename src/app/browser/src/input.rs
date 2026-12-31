//! The child window that takes a tab's mouse and keyboard input to CEF.
use crate::{send, tab_for};
use cef::{
    ImplBrowserHost, KeyEvent, KeyEventType, MouseButtonType, MouseEvent, sys::cef_event_flags_t,
};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::ScreenToClient,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::{PCWSTR, w},
};

const CLASS: PCWSTR = w!("SyzygyBrowserSurface");
const WM_MOUSELEAVE: u32 = 0x02A3;
/// Ctrl with one of these belongs to the app: address, close, reload, new tab.
const SHORTCUTS: &str = "LWRT";

fn module() -> HINSTANCE {
    // SAFETY: a null name asks for the process's own module.
    unsafe { GetModuleHandleW(None) }.unwrap_or_default().into()
}

pub(crate) fn register() {
    let class = WNDCLASSW {
        style: CS_DBLCLKS,
        lpfnWndProc: Some(dispatch),
        hInstance: module(),
        lpszClassName: CLASS,
        ..Default::default()
    };
    // SAFETY: the class names a static string and a procedure that lives as long as the module.
    unsafe { RegisterClassW(&class) };
}

/// A hidden child of `parent` for one tab.
pub(crate) fn create(parent: HWND) -> Option<HWND> {
    let style = WS_CHILD | WS_CLIPSIBLINGS;
    // SAFETY: the class is registered and `parent` was checked by the caller.
    unsafe {
        CreateWindowExW(
            WS_EX_NOPARENTNOTIFY,
            CLASS,
            w!(""),
            style,
            0,
            0,
            1,
            1,
            Some(parent),
            None,
            Some(module()),
            None,
        )
    }
    .ok()
}

pub(crate) fn destroy(window: HWND) {
    if !window.0.is_null() {
        // SAFETY: only this thread created and destroys tab windows.
        let _ = unsafe { DestroyWindow(window) };
    }
}

fn down(key: VIRTUAL_KEY) -> bool {
    // SAFETY: reading key state has no preconditions.
    unsafe { GetKeyState(key.0.into()) < 0 }
}

fn modifiers() -> u32 {
    use cef_event_flags_t as Flag;
    [
        (VK_SHIFT, Flag::CEF_EVENTFLAG_SHIFT_DOWN),
        (VK_CONTROL, Flag::CEF_EVENTFLAG_CONTROL_DOWN),
        (VK_MENU, Flag::CEF_EVENTFLAG_ALT_DOWN),
        (VK_LBUTTON, Flag::CEF_EVENTFLAG_LEFT_MOUSE_BUTTON),
        (VK_RBUTTON, Flag::CEF_EVENTFLAG_RIGHT_MOUSE_BUTTON),
        (VK_MBUTTON, Flag::CEF_EVENTFLAG_MIDDLE_MOUSE_BUTTON),
    ]
    .into_iter()
    .filter(|(key, _)| down(*key))
    .fold(0, |flags, (_, flag)| flags | flag.0 as u32)
}

/// The signed 16-bit halves of a message parameter.
fn halves(value: isize) -> (i32, i32) {
    (value as i16 as i32, (value >> 16) as i16 as i32)
}

extern "system" fn dispatch(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let tab = tab_for(window);
    let Some((tab, host)) = tab.as_ref().and_then(|tab| Some((tab, tab.host()?))) else {
        // SAFETY: forwarding the message we were given.
        return unsafe { DefWindowProcW(window, message, w, l) };
    };
    let (x, y) = halves(l.0);
    let mut point = POINT { x, y };
    if matches!(message, WM_MOUSEWHEEL | WM_MOUSEHWHEEL) {
        // SAFETY: `point` is a valid in-out parameter. Wheel positions are in screen coordinates.
        let _ = unsafe { ScreenToClient(window, &mut point) };
    }
    let mouse = MouseEvent {
        x: tab.dip(point.x),
        y: tab.dip(point.y),
        modifiers: modifiers(),
    };
    match message {
        WM_ERASEBKGND => return LRESULT(1),
        WM_SETCURSOR => {
            // SAFETY: the cursor came from CEF or the system.
            unsafe { SetCursor(Some(tab.cursor.get())) };
            return LRESULT(1);
        }
        WM_SETFOCUS => {
            host.set_focus(1);
            send(tab.id, "focus", "", 0);
        }
        WM_KILLFOCUS => host.set_focus(0),
        WM_MOUSEMOVE => {
            if !tab.tracking.replace(true) {
                let mut leave = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: window,
                    dwHoverTime: 0,
                };
                // SAFETY: `leave` is fully initialized.
                let _ = unsafe { TrackMouseEvent(&mut leave) };
            }
            host.send_mouse_move_event(Some(&mouse), 0);
        }
        WM_MOUSELEAVE => {
            tab.tracking.set(false);
            host.send_mouse_move_event(Some(&mouse), 1);
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let (_, delta) = halves(w.0 as isize);
            if message == WM_MOUSEHWHEEL || down(VK_SHIFT) {
                host.send_mouse_wheel_event(Some(&mouse), delta, 0);
            } else {
                host.send_mouse_wheel_event(Some(&mouse), 0, delta);
            }
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN | WM_RBUTTONUP
        | WM_RBUTTONDBLCLK => {
            let up = matches!(message, WM_LBUTTONUP | WM_RBUTTONUP);
            // SAFETY: capturing and focusing a window this thread owns.
            unsafe {
                if up {
                    let _ = ReleaseCapture();
                } else {
                    SetCapture(window);
                    let _ = SetFocus(Some(window));
                }
            }
            let button = if message >= WM_RBUTTONDOWN {
                MouseButtonType::RIGHT
            } else {
                MouseButtonType::LEFT
            };
            let twice = matches!(message, WM_LBUTTONDBLCLK | WM_RBUTTONDBLCLK);
            host.send_mouse_click_event(Some(&mouse), button, up.into(), if twice { 2 } else { 1 });
        }
        WM_SYSKEYDOWN | WM_SYSKEYUP | WM_KEYDOWN | WM_KEYUP | WM_CHAR | WM_SYSCHAR => {
            let shortcut = SHORTCUTS.chars().find(|key| *key as usize == w.0);
            if message == WM_KEYDOWN
                && down(VK_CONTROL)
                && let Some(key) = shortcut
            {
                send(tab.id, "shortcut", key.encode_utf8(&mut [0; 4]), 0);
                return LRESULT(0);
            }
            host.send_key_event(Some(&KeyEvent {
                type_: match message {
                    WM_CHAR | WM_SYSCHAR => KeyEventType::CHAR,
                    WM_KEYUP | WM_SYSKEYUP => KeyEventType::KEYUP,
                    _ => KeyEventType::RAWKEYDOWN,
                },
                modifiers: mouse.modifiers,
                windows_key_code: w.0 as i32,
                native_key_code: l.0 as i32,
                is_system_key: matches!(message, WM_SYSKEYDOWN | WM_SYSKEYUP | WM_SYSCHAR).into(),
                ..Default::default()
            }));
        }
        // SAFETY: forwarding the message we were given.
        _ => return unsafe { DefWindowProcW(window, message, w, l) },
    }
    LRESULT(0)
}
