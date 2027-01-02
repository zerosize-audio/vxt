//! Local patch (see README.md): what the editor needs to know of its window on Windows, and the focus
//! while a text field is open.

use std::ptr::null_mut;

use baseview::WindowContext;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetCapture, GetFocus, SetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetParent, IsIconic, IsWindow, IsWindowVisible,
};

fn hwnd(window: &WindowContext) -> HWND {
    match window.window_handle().map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get() as HWND,
        _ => null_mut(),
    }
}

/// Whether the user can see the window: it and the host's window around it are shown.
pub(crate) fn is_visible(window: &WindowContext) -> bool {
    let hwnd = hwnd(window);
    unsafe { IsWindowVisible(hwnd) != 0 && IsIconic(GetAncestor(hwnd, GA_ROOT)) == 0 }
}

/// Whether the window gets the mouse wherever it is, as it does while a button is held.
pub(crate) fn has_mouse(window: &WindowContext) -> bool {
    unsafe { GetCapture() == hwnd(window) }
}

/// The window that had the focus before the field's.
pub(crate) struct Typing(HWND);

/// Gives the window the focus for a field. baseview then hands it its keys ahead of the host's message
/// loop, which would act on them as shortcuts.
pub(crate) fn begin_typing(window: &WindowContext, before: Option<Typing>) -> Typing {
    let focused = unsafe { GetFocus() };
    if focused == hwnd(window) {
        return before.unwrap_or(Typing(null_mut()));
    }
    if let Err(e) = window.focus() {
        crate::window::report_focus(&e);
    }
    Typing(focused)
}

/// Gives the focus back, if the window still has it: the user may have gone elsewhere.
pub(crate) fn end_typing(window: &WindowContext, Typing(before): Typing) {
    let hwnd = hwnd(window);
    unsafe {
        if GetFocus() != hwnd {
            return;
        }
        let to = if IsWindow(before) != 0 { before } else { GetParent(hwnd) };
        if !to.is_null() {
            SetFocus(to);
        }
    }
}

/// Typing with real windows and a host that keeps every key its message loop sees.
#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::num::NonZeroIsize;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use baseview::dpi::LogicalSize;
    use baseview::{
        Event, EventStatus, HandlerError, TimerHandle, Window, WindowHandler, WindowSettings,
        WindowSize,
    };
    use raw_window_handle::{HandleError, Win32WindowHandle, WindowHandle};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_RETURN;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
        PostMessageW, WM_CHAR, WM_KEYDOWN, WM_KEYUP, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    use super::*;

    struct Host(HWND);

    impl HasWindowHandle for Host {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            let hwnd = NonZeroIsize::new(self.0 as isize).ok_or(HandleError::Unavailable)?;
            // SAFETY: the window lives as long as the host.
            Ok(unsafe { WindowHandle::borrow_raw(Win32WindowHandle::new(hwnd).into()) })
        }
    }

    impl Host {
        fn open() -> Self {
            let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
            let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
            let none = null_mut();
            let hwnd = unsafe {
                CreateWindowExW(
                    0, class.as_ptr(), none, style, 0, 0, 400, 300, null_mut(), null_mut(), null_mut(), null_mut(),
                )
            };
            assert!(!hwnd.is_null(), "the host window opens");
            Self(hwnd)
        }

        /// The host's message loop until `done`. It acts on every key it sees itself, as a DAW does with
        /// its shortcuts, and passes none on. Returns how many it saw.
        fn run(&self, done: impl Fn() -> bool) -> usize {
            let mut kept = 0;
            let end = Instant::now() + Duration::from_secs(10);
            while !done() {
                assert!(Instant::now() < end, "timed out");
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                while unsafe { PeekMessageW(&raw mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                    if matches!(msg.message, WM_KEYDOWN | WM_KEYUP | WM_CHAR) {
                        kept += 1;
                    } else {
                        unsafe { DispatchMessageW(&raw const msg) };
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            kept
        }
    }

    /// Press a key as the system does: it goes to the window with the focus.
    fn press(vk: u16, scan_code: isize) {
        let posted =
            unsafe { PostMessageW(GetFocus(), WM_KEYDOWN, usize::from(vk), (scan_code << 16) | 1) };
        assert_ne!(posted, 0);
    }

    #[derive(Default)]
    struct Shared {
        field_open: Cell<bool>,
        keys: RefCell<Vec<String>>,
    }

    struct Editor {
        window: WindowContext,
        shared: Rc<Shared>,
        typing: RefCell<Option<Typing>>,
    }

    impl WindowHandler for Editor {
        fn draw(&self) -> Result<(), HandlerError> {
            Ok(())
        }
        fn resized(&self, _: WindowSize) -> Result<(), HandlerError> {
            Ok(())
        }
        fn on_event(&self, event: Event) -> EventStatus {
            if let Event::Keyboard(key) = event {
                self.shared.keys.borrow_mut().push(key.key.to_string());
            }
            EventStatus::Captured
        }
        fn on_timer(&self, _: &TimerHandle) {
            let typing = self.typing.take();
            match (self.shared.field_open.get(), typing) {
                (true, None) => {
                    let typing = begin_typing(&self.window, None);
                    self.typing.replace(Some(typing));
                }
                (false, Some(typing)) => end_typing(&self.window, typing),
                (_, typing) => {
                    self.typing.replace(typing);
                }
            }
        }
    }

    #[test]
    fn an_open_field_gets_the_keys_and_the_host_gets_them_back() {
        let host = Host::open();
        unsafe { SetFocus(host.0) };
        let shared = Rc::new(Shared::default());
        // The handler stays on this thread; the window asks for `Send` all the same.
        struct Same(Rc<Shared>);
        unsafe impl Send for Same {}
        let same = Same(Rc::clone(&shared));
        let settings = WindowSettings::new()
            .with_title("typing")
            .with_size(LogicalSize::new(200.0, 100.0))
            .with_parent(&host);
        let editor = Window::create(settings, move |window: WindowContext| {
            let same = same;
            window.create_timer(Duration::from_millis(5))?;
            Ok::<_, HandlerError>(Editor {
                window,
                shared: same.0,
                typing: RefCell::new(None),
            })
        })
        .expect("the editor opens");

        // No field is open: the host has the keyboard.
        unsafe { SetFocus(host.0) };
        press(0x31, 0x02);
        let pressed = Instant::now();
        assert_eq!(host.run(|| pressed.elapsed() > Duration::from_millis(100)), 1);
        assert!(shared.keys.borrow().is_empty());

        shared.field_open.set(true);
        host.run(|| unsafe { GetFocus() } != host.0);
        for (typed, (vk, scan_code)) in [(0x31, 0x02), (VK_RETURN, 0x1C)].into_iter().enumerate() {
            press(vk, scan_code);
            let seen = host.run(|| shared.keys.borrow().len() > typed);
            assert_eq!(seen, 0, "the host sees no key of the field");
        }
        assert_eq!(*shared.keys.borrow(), ["1", "Enter"]);

        shared.field_open.set(false);
        host.run(|| unsafe { GetFocus() } == host.0);
        press(0x31, 0x02);
        let pressed = Instant::now();
        let seen = host.run(|| pressed.elapsed() > Duration::from_millis(100));
        assert_eq!(seen, 1, "the host has its keys again");
        assert_eq!(shared.keys.borrow().len(), 2);

        // Closed with the field open: the host's loop still runs.
        shared.field_open.set(true);
        host.run(|| unsafe { GetFocus() } != host.0);
        drop(editor);
        unsafe { SetFocus(host.0) };
        press(0x31, 0x02);
        let pressed = Instant::now();
        assert_eq!(host.run(|| pressed.elapsed() > Duration::from_millis(100)), 1);
        unsafe { DestroyWindow(host.0) };
    }
}
