//! Keyboard input for a text field in an embedded window. Added by vxt-plugin (issue #15).
//!
//! A child window gets no keys until something gives it the focus, and a click does not. With the
//! focus, the host still sees each key first: its message loop may take Enter and Tab for its own
//! dialog, or act on a letter as a shortcut. So while a field is open the window has the focus, and a
//! message hook on its thread hands it its keys before the host's loop gets them. Both end with the
//! field, and the focus goes back to where it was.

use std::cell::Cell;
use std::ptr::null_mut;

use winapi::shared::minwindef::{LPARAM, LRESULT, WPARAM};
use winapi::shared::windef::{HHOOK, HWND};
use winapi::um::processthreadsapi::GetCurrentThreadId;
use winapi::um::winuser::{
    CallNextHookEx, DispatchMessageW, GetFocus, GetParent, IsWindow, SetFocus, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, HC_ACTION, MSG, PM_REMOVE, WH_GETMESSAGE, WM_CHAR,
    WM_KEYDOWN, WM_KEYUP, WM_NULL,
};

#[derive(Clone, Copy)]
pub(super) struct Typing {
    /// The window whose field is open.
    hwnd: HWND,
    /// Null if Windows refused the hook; the window then has the focus alone.
    hook: HHOOK,
    /// The window that had the focus before, or null.
    before: HWND,
}

thread_local! {
    /// One per thread, as the focus is: the editors of one host usually share its UI thread.
    static TYPING: Cell<Option<Typing>> = const { Cell::new(None) };
}

/// Give `hwnd`, a window of this thread, the focus and its keys ahead of the host.
pub(super) unsafe fn begin(hwnd: HWND) {
    let focused = GetFocus();
    let typing = match TYPING.get() {
        // The user went to another window and came back to the field.
        Some(typing) if typing.hwnd == hwnd => Typing {
            before: if focused == hwnd { typing.before } else { focused },
            ..typing
        },
        // A field in another editor was open: this one returns the focus to where that one got it.
        Some(typing) => Typing {
            hwnd,
            before: if focused == typing.hwnd { typing.before } else { focused },
            ..typing
        },
        None => Typing {
            hwnd,
            hook: SetWindowsHookExW(WH_GETMESSAGE, Some(hook), null_mut(), GetCurrentThreadId()),
            before: if focused == hwnd { null_mut() } else { focused },
        },
    };
    TYPING.set(Some(typing));
    if focused != hwnd {
        SetFocus(hwnd);
    }
}

/// Undo [`begin`]. The focus moves only if `hwnd` still has it: the user may have gone elsewhere.
pub(super) unsafe fn end(hwnd: HWND) {
    let Some(typing) = stop(hwnd) else { return };
    if GetFocus() != hwnd {
        return;
    }
    let to = if IsWindow(typing.before) != 0 { typing.before } else { GetParent(hwnd) };
    if !to.is_null() {
        SetFocus(to);
    }
}

/// Remove the hook of `hwnd`, if it is the window being typed in. Also for a window on its way out:
/// the hook is code of this library, which the host may unload next.
pub(super) unsafe fn stop(hwnd: HWND) -> Option<Typing> {
    let typing = TYPING.get().filter(|typing| typing.hwnd == hwnd)?;
    TYPING.set(None);
    if !typing.hook.is_null() {
        UnhookWindowsHookEx(typing.hook);
    }
    Some(typing)
}

/// Runs inside the host's `GetMessageW` or `PeekMessageW`. A key of the window being typed in is
/// dispatched here, and the host gets an empty message in its place. Keys with Alt are left to the
/// host, for its menus and Alt+F4.
unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION && wparam == PM_REMOVE as WPARAM {
        let msg = &mut *(lparam as *mut MSG);
        let ours = TYPING.get().is_some_and(|typing| typing.hwnd == msg.hwnd);
        if ours && matches!(msg.message, WM_KEYDOWN | WM_KEYUP | WM_CHAR) {
            let key = *msg;
            msg.message = WM_NULL;
            msg.wParam = 0;
            msg.lParam = 0;
            // Posts the `WM_CHAR` of a key that writes something.
            TranslateMessage(&key);
            DispatchMessageW(&key);
        }
    }
    CallNextHookEx(null_mut(), code, wparam, lparam)
}
