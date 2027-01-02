#![expect(clippy::unwrap_used, reason = "To be refactored later")]

use std::{
    cell::Cell,
    collections::HashSet,
    ffi::c_int,
    ptr,
    sync::{LazyLock, RwLock},
};

use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, POINT, WPARAM},
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::WindowsAndMessaging::{
        CallNextHookEx, GetMessageTime, SetWindowsHookExW, UnhookWindowsHookEx, HC_ACTION, HHOOK,
        MSG, PM_REMOVE, WH_GETMESSAGE, WM_CHAR, WM_KEYDOWN, WM_KEYUP, WM_SYSCHAR, WM_SYSKEYDOWN,
        WM_SYSKEYUP, WM_USER,
    },
};

use super::keyboard::SCAN_MASK;
use super::*;
use crate::wrappers::win32::window::wnd_proc;
use crate::EventStatus;

// Patched for the Zerosize kit: a key that the window ignores is left to the host.

// track all windows opened by this instance of baseview
// we use an RwLock here since the vast majority of uses (event interceptions)
// will only need to read from the HashSet
static HOOK_STATE: LazyLock<RwLock<KeyboardHookState>> = LazyLock::new(RwLock::default);

thread_local! {
    // what the window said to the last key event
    static ANSWER: Cell<EventStatus> = const { Cell::new(EventStatus::Ignored) };
    // the last message left to the host. Its loop may still dispatch it to the window, which has seen it
    static LEFT_TO_HOST: Cell<Option<KeyMessage>> = const { Cell::new(None) };
    // the window and scan code of the last key press, if it was left to the host: the characters that the
    // host's TranslateMessage makes of it are the host's too
    static LEFT_PRESS: Cell<Option<(HWND, LPARAM)>> = const { Cell::new(None) };
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct KeyMessage {
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    time: u32,
}

/// Notes what the window said to a key event.
pub(crate) fn answer(status: EventStatus) {
    ANSWER.set(status);
}

/// Whether the message being dispatched was offered to the window before, and left to the host.
pub(crate) fn was_left_to_host(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
    let time = unsafe { GetMessageTime() } as u32;
    LEFT_TO_HOST.get() == Some(KeyMessage { hwnd, message, wparam, lparam, time })
}

pub(crate) struct KeyboardHookHandle(HWNDWrapper);

#[derive(Default)]
struct KeyboardHookState {
    hook: Option<HHOOK>,
    open_windows: HashSet<HWNDWrapper>,
}

#[derive(Hash, PartialEq, Eq, Clone, Copy)]
struct HWNDWrapper(HWND);

// SAFETY: it's a pointer behind an RwLock. we'll live
unsafe impl Send for KeyboardHookState {}
unsafe impl Sync for KeyboardHookState {}

// SAFETY: we never access the underlying HWND ourselves, just use it as a HashSet entry
unsafe impl Send for HWNDWrapper {}
unsafe impl Sync for HWNDWrapper {}

impl Drop for KeyboardHookHandle {
    fn drop(&mut self) {
        deinit_keyboard_hook(self.0);
    }
}

// initialize keyboard hook
// some DAWs (particularly Ableton) intercept incoming keyboard messages,
// but we're naughty so we intercept them right back
pub(crate) fn init_keyboard_hook(hwnd: HWND) -> KeyboardHookHandle {
    let state = &mut *HOOK_STATE.write().unwrap();

    // register hwnd to global window set
    state.open_windows.insert(HWNDWrapper(hwnd));

    if state.hook.is_some() {
        // keyboard hook already exists, just return handle
        KeyboardHookHandle(HWNDWrapper(hwnd))
    } else {
        // keyboard hook doesn't exist (no windows open before this), create it
        let new_hook = unsafe {
            SetWindowsHookExW(
                WH_GETMESSAGE,
                Some(keyboard_hook_callback),
                GetModuleHandleW(ptr::null()),
                GetCurrentThreadId(),
            )
        };

        state.hook = Some(new_hook);

        KeyboardHookHandle(HWNDWrapper(hwnd))
    }
}

fn deinit_keyboard_hook(hwnd: HWNDWrapper) {
    let state = &mut *HOOK_STATE.write().unwrap();

    state.open_windows.remove(&hwnd);

    if state.open_windows.is_empty() {
        if let Some(hhook) = state.hook {
            unsafe {
                UnhookWindowsHookEx(hhook);
            }

            state.hook = None;
        }
    }
}

unsafe extern "system" fn keyboard_hook_callback(
    n_code: c_int, wparam: WPARAM, lparam: LPARAM,
) -> isize {
    let msg = lparam as *mut MSG;

    if n_code == HC_ACTION as i32 && wparam == PM_REMOVE as usize && offer_message_to_baseview(msg)
    {
        *msg = MSG {
            hwnd: ptr::null_mut(),
            message: WM_USER,
            wParam: 0,
            lParam: 0,
            time: 0,
            pt: POINT { x: 0, y: 0 },
        };

        0
    } else {
        CallNextHookEx(ptr::null_mut(), n_code, wparam, lparam)
    }
}

// check if `msg` is a keyboard message addressed to a window
// in KeyboardHookState::open_windows, and intercept it if so,
// unless the window ignores the key: then it is the host's
unsafe fn offer_message_to_baseview(msg: *mut MSG) -> bool {
    let msg = &*msg;

    // if this isn't a keyboard message, ignore it
    match msg.message {
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP | WM_CHAR | WM_SYSCHAR => {}

        _ => return false,
    }

    // check if this is one of our windows
    if !HOOK_STATE.read().unwrap().open_windows.contains(&HWNDWrapper(msg.hwnd)) {
        return false;
    }

    let press = (msg.hwnd, msg.lParam & SCAN_MASK);
    let is_press = matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN);
    let is_char = matches!(msg.message, WM_CHAR | WM_SYSCHAR);

    let ignored = if is_char && LEFT_PRESS.get() == Some(press) {
        true
    } else {
        ANSWER.set(EventStatus::Captured);
        let _ = wnd_proc::<BaseviewWindow>(msg.hwnd, msg.message, msg.wParam, msg.lParam);
        ANSWER.get() == EventStatus::Ignored
    };

    if is_press {
        LEFT_PRESS.set(ignored.then_some(press));
    }
    LEFT_TO_HOST.set(ignored.then_some(KeyMessage {
        hwnd: msg.hwnd,
        message: msg.message,
        wparam: msg.wParam,
        lparam: msg.lParam,
        time: msg.time,
    }));

    !ignored
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::num::NonZeroIsize;
    use std::ptr::null_mut;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use raw_window_handle::{
        HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle,
    };
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{SetFocus, VK_SPACE};
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    use crate::dpi::LogicalSize;
    use crate::{
        Event, EventStatus, HandlerError, Window, WindowContext, WindowHandler, WindowSettings,
        WindowSize,
    };

    struct Host(HWND);

    impl HasWindowHandle for Host {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            let hwnd = NonZeroIsize::new(self.0 as isize).ok_or(HandleError::Unavailable)?;
            // SAFETY: the window lives as long as the host.
            Ok(unsafe { WindowHandle::borrow_raw(Win32WindowHandle::new(hwnd).into()) })
        }
    }

    #[derive(Default)]
    struct Shared {
        hwnd: Cell<isize>,
        wants_keys: Cell<bool>,
        keys: RefCell<Vec<String>>,
    }

    struct Editor(Rc<Shared>);

    impl WindowHandler for Editor {
        fn draw(&self) -> Result<(), HandlerError> {
            Ok(())
        }
        fn resized(&self, _: WindowSize) -> Result<(), HandlerError> {
            Ok(())
        }
        fn on_event(&self, event: Event) -> EventStatus {
            let Event::Keyboard(key) = event else { return EventStatus::Ignored };
            self.0.keys.borrow_mut().push(format!("{:?} {}", key.state, key.key));
            if self.0.wants_keys.get() {
                EventStatus::Captured
            } else {
                EventStatus::Ignored
            }
        }
    }

    /// The loop of a host that looks at each key before it dispatches it. Returns the keys it saw.
    fn host_loop() -> Vec<u32> {
        let mut seen = Vec::new();
        let end = Instant::now() + Duration::from_millis(200);
        while Instant::now() < end {
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            while unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                if matches!(msg.message, WM_KEYDOWN | WM_KEYUP | WM_CHAR) {
                    seen.push(msg.message);
                }
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        seen
    }

    /// Press and release Space in a window that has the focus. Returns the keys that the host saw.
    fn space(hwnd: HWND) -> Vec<u32> {
        let scan = 0x39 << 16;
        let mut seen = Vec::new();
        for (message, lparam) in [(WM_KEYDOWN, scan | 1), (WM_KEYUP, scan | 0xC000_0001)] {
            assert_ne!(unsafe { PostMessageW(hwnd, message, VK_SPACE.into(), lparam) }, 0);
            seen.extend(host_loop());
        }
        seen
    }

    #[test]
    fn a_key_the_window_ignores_is_left_to_the_host() {
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
        let none = null_mut();
        let host = Host(unsafe {
            CreateWindowExW(0, class.as_ptr(), none, style, 0, 0, 400, 300, none.cast(), none.cast(), none.cast(), none.cast())
        });
        assert!(!host.0.is_null(), "the host window opens");

        let shared = Rc::new(Shared::default());
        // The handler stays on this thread; the window asks for `Send` all the same.
        struct Same(Rc<Shared>);
        unsafe impl Send for Same {}
        let same = Same(Rc::clone(&shared));
        let settings =
            WindowSettings::new().with_size(LogicalSize::new(200.0, 100.0)).with_parent(&host);
        let editor = Window::create(settings, move |window: WindowContext| {
            let same = same;
            if let Ok(RawWindowHandle::Win32(handle)) = window.window_handle().map(|h| h.as_raw()) {
                same.0.hwnd.set(handle.hwnd.get());
            }
            Ok::<_, HandlerError>(Editor(same.0))
        })
        .expect("the editor opens");
        let hwnd = shared.hwnd.get() as HWND;
        unsafe { SetFocus(hwnd) };
        host_loop();

        assert_eq!(space(hwnd), [WM_KEYDOWN, WM_CHAR, WM_KEYUP], "the host gets the key");
        assert_eq!(shared.keys.take(), ["Down  ", "Up  "], "the window is told once");

        shared.wants_keys.set(true);
        assert_eq!(space(hwnd), [], "the window keeps the key");
        assert_eq!(shared.keys.take(), ["Down  ", "Up  "]);

        drop(editor);
        unsafe { DestroyWindow(host.0) };
    }
}
