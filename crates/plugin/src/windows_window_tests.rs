//! The editor's window on Windows, with real windows: typing in it (issue #15, the vendored baseview's
//! `begin_typing` and `end_typing`, with a host that keeps every key its message loop sees), and opening
//! it without a graphics driver.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::rc::Rc;
use std::time::{Duration, Instant};

use baseview::gl::GlConfig;
use baseview::{Event, EventStatus, Size, Window, WindowHandler, WindowOpenOptions, WindowScalePolicy};
use raw_window_handle::{HasRawWindowHandle, RawWindowHandle, Win32WindowHandle};
use winapi::shared::windef::HWND;
use winapi::um::winuser::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetFocus, GetWindow, GetWindowTextW, IsWindow, PeekMessageW,
    PostMessageW, SendMessageW, SetFocus, GW_CHILD, MSG, PM_REMOVE, VK_RETURN, WM_CHAR, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

struct Host(HWND);

unsafe impl HasRawWindowHandle for Host {
    fn raw_window_handle(&self) -> RawWindowHandle {
        let mut handle = Win32WindowHandle::empty();
        handle.hwnd = self.0.cast::<c_void>();
        RawWindowHandle::Win32(handle)
    }
}

impl Host {
    fn open() -> Self {
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
        let hwnd = unsafe {
            CreateWindowExW(0, class.as_ptr(), null_mut(), style, 0, 0, 400, 300, null_mut(), null_mut(), null_mut(), null_mut())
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
fn press(vk: i32, scan_code: isize) {
    let vk = usize::try_from(vk).expect("a key code");
    assert_ne!(unsafe { PostMessageW(GetFocus(), WM_KEYDOWN, vk, scan_code << 16 | 1) }, 0);
}

#[derive(Default)]
struct Shared {
    field_open: Cell<bool>,
    keys: RefCell<Vec<String>>,
}

struct Editor {
    shared: Rc<Shared>,
    was_open: bool,
}

impl WindowHandler for Editor {
    fn on_frame(&mut self, window: &mut Window) {
        let open = self.shared.field_open.get();
        if open && !self.was_open {
            window.begin_typing();
        } else if !open && self.was_open {
            window.end_typing();
        }
        self.was_open = open;
    }

    fn on_event(&mut self, _window: &mut Window, event: Event) -> EventStatus {
        if let Event::Keyboard(key) = event {
            self.shared.keys.borrow_mut().push(key.key.to_string());
        }
        EventStatus::Captured
    }
}

#[test]
fn an_open_field_gets_the_keys_and_the_host_gets_them_back() {
    let host = Host::open();
    unsafe { SetFocus(host.0) };
    let shared = Rc::new(Shared::default());
    // The handler stays on this thread; `open_parented` asks for `Send` all the same.
    struct Same(Rc<Shared>);
    unsafe impl Send for Same {}
    let same = Same(Rc::clone(&shared));
    let options = WindowOpenOptions {
        title: "typing".to_owned(),
        size: Size::new(200.0, 100.0),
        scale: WindowScalePolicy::ScaleFactor(1.0),
        gl_config: None,
    };
    let mut editor = Window::open_parented(&host, options, move |_| {
        let same = same;
        Editor { shared: same.0, was_open: false }
    });

    // No field is open: the host has the keyboard.
    press(0x31, 0x02);
    let pressed = Instant::now();
    assert_eq!(host.run(|| pressed.elapsed() > Duration::from_millis(100)), 1);
    assert!(shared.keys.borrow().is_empty());

    shared.field_open.set(true);
    host.run(|| unsafe { GetFocus() } != host.0);
    // One after the other: a posted key comes before the character of the key posted ahead of it, which
    // a key from the keyboard never does.
    for (typed, (vk, scan_code)) in [(0x31, 0x02), (VK_RETURN, 0x1C)].into_iter().enumerate() {
        press(vk, scan_code);
        assert_eq!(host.run(|| shared.keys.borrow().len() > typed), 0, "the host sees no key of the field");
    }
    assert_eq!(*shared.keys.borrow(), ["1", "Enter"]);

    shared.field_open.set(false);
    host.run(|| unsafe { GetFocus() } == host.0);
    press(0x31, 0x02);
    let pressed = Instant::now();
    assert_eq!(host.run(|| pressed.elapsed() > Duration::from_millis(100)), 1, "the host has its keys again");
    assert_eq!(shared.keys.borrow().len(), 2);

    // Closed with the field open: the hook goes with the window, and the host's loop still runs.
    shared.field_open.set(true);
    host.run(|| unsafe { GetFocus() } != host.0);
    editor.close();
    unsafe { SetFocus(host.0) };
    press(0x31, 0x02);
    let pressed = Instant::now();
    assert_eq!(host.run(|| pressed.elapsed() > Duration::from_millis(100)), 1);
    unsafe { DestroyWindow(host.0) };
}

/// No driver has OpenGL 99, so this window fails as one does on a computer without a graphics driver. It
/// says so, and the host goes on.
#[test]
fn a_window_without_opengl_says_so_and_closes() {
    let host = Host::open();
    let options = WindowOpenOptions {
        title: "no OpenGL".to_owned(),
        size: Size::new(400.0, 200.0),
        scale: WindowScalePolicy::SystemScaleFactor,
        gl_config: Some(GlConfig { version: (99, 0), ..GlConfig::default() }),
    };
    let mut editor = Window::open_parented(&host, options, |_| -> Editor { panic!("there is nothing to draw with") });
    assert!(editor.is_open());

    let window = unsafe { GetWindow(host.0, GW_CHILD) };
    let mut text = [0; 200];
    let length = unsafe { GetWindowTextW(GetWindow(window, GW_CHILD), text.as_mut_ptr(), 200) };
    let text = String::from_utf16_lossy(&text[..usize::try_from(length).expect("a length")]);
    assert!(text.contains("needs OpenGL 3.2"), "the window says {text:?}");

    // Its frame timer, the mouse and the keys do nothing.
    for message in [WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_KEYDOWN, WM_KEYUP] {
        unsafe { SendMessageW(window, message, 0, 0) };
    }
    let opened = Instant::now();
    host.run(|| opened.elapsed() > Duration::from_millis(100));

    editor.close();
    assert!(!editor.is_open());
    assert_eq!(unsafe { IsWindow(window) }, 0, "the window is gone");
    unsafe { DestroyWindow(host.0) };
}
