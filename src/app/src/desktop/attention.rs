//! Tell the operator which chats came to rest while they were elsewhere.
//! Arriving at the end of a transcript reads it. The marks are desktop view
//! state and are saved with the layout, outside the execution log.
use super::*;
use std::collections::BTreeSet;

impl Desktop {
    /// Chats whose transcript ends on screen. None while no one can see them.
    fn in_view(&self, window: &Window) -> Option<BTreeSet<usize>> {
        let covered = self.settings_page.open || (self.editing && self.editor.is_some());
        (window.is_window_active() && !covered).then(|| {
            self.mounted
                .iter()
                .map(|id| &self.tabs[id])
                .filter(|tab| !tab.is_browser() && tab.following())
                .map(|tab| tab.page.index)
                .collect()
        })
    }

    /// Only an arrival reads a chat. One the operator marked while at its end
    /// keeps its dot until they leave and come back.
    pub(super) fn notice_reading(&mut self, window: &Window) {
        let Some(seen) = self.in_view(window) else {
            return;
        };
        let mut read = false;
        for &index in seen.difference(&self.reading) {
            read |= std::mem::take(&mut self.chats[index].unread);
        }
        self.reading = seen;
        if read {
            self.save_layout();
        }
    }

    /// A run ended without the operator stopping it.
    pub(super) fn settled(&mut self, index: usize, window: &Window, cx: &mut Context<Self>) {
        if self.home.preferences().is_ok_and(|p| p.completion_sound) {
            cx.background_executor().spawn(async { chime() }).detach();
        }
        if self
            .in_view(window)
            .is_some_and(|seen| seen.contains(&index))
        {
            return;
        }
        // The end can be on screen in a window nobody is looking at. Coming
        // back to it then counts as an arrival.
        self.reading.remove(&index);
        self.set_unread(index, true);
    }

    pub(super) fn set_unread(&mut self, index: usize, unread: bool) {
        if std::mem::replace(&mut self.chats[index].unread, unread) != unread {
            self.save_layout();
        }
    }
}

/// The system's notification sound, which follows the operator's sound scheme.
#[cfg(windows)]
fn chime() {
    use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ALIAS, SND_ASYNC};
    // SAFETY: the alias is a static NUL-terminated string. An alias needs no module.
    unsafe {
        PlaySoundW(
            windows_sys::w!("Notification.Default"),
            std::ptr::null_mut(),
            SND_ALIAS | SND_ASYNC,
        );
    }
}

#[cfg(not(windows))]
fn chime() {}
