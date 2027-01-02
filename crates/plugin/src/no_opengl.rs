//! What the host's window says on Windows when the editor cannot open, as on a computer without a graphics
//! driver.

use std::ptr::null_mut;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, GetClientRect, WS_CHILD, WS_VISIBLE};

const TEXT: &str = "\r\n\r\nThis window needs OpenGL 3.2, and the graphics driver in use does not have it.\r\n\
    The plugin itself keeps working.";

/// Centred text (`SS_CENTER`, which windows-sys keeps with the controls).
const CENTRED: u32 = 1;

/// The text in the host's window, until this is dropped or the host's window goes. Holds the control's `HWND`.
pub(crate) struct Notice(isize);

impl Drop for Notice {
    fn drop(&mut self) {
        // SAFETY: a window that is already gone only makes this fail.
        unsafe { DestroyWindow(self.0 as HWND) };
    }
}

/// Fill the host's window with the text, in a control that Windows draws itself.
pub(crate) fn show(parent: &impl HasWindowHandle) -> Option<Notice> {
    let Ok(RawWindowHandle::Win32(parent)) = parent.window_handle().map(|handle| handle.as_raw()) else { return None };
    let parent = parent.hwnd.get() as HWND;
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<_>>();
    let (class, text) = (wide("STATIC"), wide(TEXT));
    let mut area = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    // SAFETY: the texts end with a zero, and Windows checks the window itself.
    let notice = unsafe {
        GetClientRect(parent, &raw mut area);
        CreateWindowExW(
            0,
            class.as_ptr(),
            text.as_ptr(),
            WS_CHILD | WS_VISIBLE | CENTRED,
            0,
            0,
            area.right,
            area.bottom,
            parent,
            null_mut(),
            null_mut(),
            null_mut(),
        )
    };
    (!notice.is_null()).then_some(Notice(notice as isize))
}
