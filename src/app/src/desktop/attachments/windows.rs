//! GPUI reads registered PNG/JFIF/GIF formats, but returns Explorer file
//! drops as concatenated text and cannot read a bitmap-only screenshot.
use super::Source;
use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf, ptr};
use windows_sys::Win32::{
    System::{
        DataExchange::{
            CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        },
        Memory::{GlobalLock, GlobalSize, GlobalUnlock},
        Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT},
    },
    UI::Shell::DragQueryFileW,
};

pub(super) fn clipboard(bitmap: bool) -> Vec<Source> {
    // Never interpret plain text (including paths and URLs) as files.
    let format = unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT.into()) != 0 {
            return Vec::new();
        } else if IsClipboardFormatAvailable(CF_HDROP.into()) != 0 {
            CF_HDROP
        } else if bitmap && IsClipboardFormatAvailable(CF_DIB.into()) != 0 {
            CF_DIB
        } else {
            return Vec::new();
        }
    };
    // SAFETY: clipboard handles are borrowed only between Open and Close.
    // Copy the data while locked. Windows retains ownership of the handle.
    unsafe {
        if OpenClipboard(ptr::null_mut()) == 0 {
            return Vec::new();
        }
        let data = GetClipboardData(format.into());
        let mut sources = Vec::new();
        if !data.is_null() {
            if format == CF_HDROP {
                let count = DragQueryFileW(data, u32::MAX, ptr::null_mut(), 0);
                for i in 0..count {
                    let len = DragQueryFileW(data, i, ptr::null_mut(), 0);
                    let mut name = vec![0; len as usize + 1];
                    let n = DragQueryFileW(data, i, name.as_mut_ptr(), len + 1);
                    let path = PathBuf::from(OsString::from_wide(&name[..n as usize]));
                    if !image::ImageFormat::from_path(&path).is_ok_and(super::decode::supported) {
                        sources.clear();
                        break;
                    }
                    sources.push(Source::File(path));
                }
            } else {
                let len = GlobalSize(data);
                if len > 0 && len <= 128 * 1024 * 1024 {
                    let bytes = GlobalLock(data).cast::<u8>();
                    if !bytes.is_null() {
                        sources.push(Source::Bitmap(
                            std::slice::from_raw_parts(bytes, len).to_vec(),
                        ));
                        GlobalUnlock(data);
                    }
                }
            }
        }
        CloseClipboard();
        sources
    }
}
