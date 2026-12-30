//! Relay Windows suspend notifications to the desktop's normal Stop action.
use super::{Context, Desktop};
use std::{ffi::c_void, ptr, sync::Mutex};
use windows_sys::Win32::{
    System::Power::{
        DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, PowerRegisterSuspendResumeNotification,
        PowerUnregisterSuspendResumeNotification,
    },
    UI::WindowsAndMessaging::{DEVICE_NOTIFY_CALLBACK, PBT_APMSUSPEND},
};

// The desktop has one window. Keep the callback independent of its lifetime:
// a late notification must never dereference a released GPUI entity.
static SUSPEND: Mutex<Option<async_channel::Sender<()>>> = Mutex::new(None);

#[cfg(all(test, feature = "desktop-tests"))]
#[path = "../../tests/unit/power.rs"]
mod tests;

unsafe extern "system" fn notify(_: *const c_void, event: u32, _: *const c_void) -> u32 {
    if event == PBT_APMSUSPEND
        && let Ok(sender) = SUSPEND.lock()
        && let Some(sender) = sender.as_ref()
    {
        let _ = sender.try_send(());
    }
    0
}

pub(super) fn watch(cx: &mut Context<Desktop>) {
    let (sender, receiver) = async_channel::bounded(1);
    let mut params = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
        Callback: Some(notify),
        Context: ptr::null_mut(),
    };
    let mut handle = ptr::null_mut();
    // SAFETY: Windows copies the callback and null context during registration.
    // The registration handle is paired with the desktop's release below.
    let error = unsafe {
        PowerRegisterSuspendResumeNotification(
            DEVICE_NOTIFY_CALLBACK,
            ptr::from_mut(&mut params).cast(),
            &mut handle,
        )
    };
    if error != 0 {
        eprintln!(
            "Windows sleep notifications unavailable: {}",
            std::io::Error::from_raw_os_error(error as i32)
        );
        return;
    }
    *SUSPEND.lock().unwrap() = Some(sender);
    cx.on_release(move |_, _| {
        SUSPEND.lock().unwrap().take();
        // SAFETY: the registration succeeded and only this callback owns it.
        unsafe { PowerUnregisterSuspendResumeNotification(handle as isize) };
    })
    .detach();
    cx.spawn(async move |this, cx| {
        while receiver.recv().await.is_ok() {
            if this
                .update(cx, |desktop, cx| {
                    // Chat indices include running roots without a visible tab.
                    for index in 0..desktop.chats.len() {
                        if desktop.chats[index].busy {
                            desktop.stop(index, cx);
                        }
                    }
                })
                .is_err()
            {
                break;
            }
        }
    })
    .detach();
}
