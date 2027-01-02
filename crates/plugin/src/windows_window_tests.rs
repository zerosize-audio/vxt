//! Opening the editor's window on Windows without a graphics driver, with real windows. Typing in it is tested
//! in `vendor/egui-baseview/src/windows.rs`.

use std::num::NonZeroIsize;
use std::ptr::null_mut;

use nice_plug_egui::{App, EguiWindow, EguiWindowSettings, Frame, GraphicsConfig};
use raw_window_handle::{HandleError, HasWindowHandle, Win32WindowHandle, WindowHandle};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GW_CHILD, GetWindow, GetWindowTextW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

struct Host(HWND);

impl HasWindowHandle for Host {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let hwnd = NonZeroIsize::new(self.0 as isize).ok_or(HandleError::Unavailable)?;
        // SAFETY: the window lives as long as the host.
        Ok(unsafe { WindowHandle::borrow_raw(Win32WindowHandle::new(hwnd).into()) })
    }
}

struct Nothing;

impl App for Nothing {
    fn ui(&mut self, _: &mut egui::Ui, _: &mut Frame) {
        panic!("there is nothing to draw with");
    }
}

/// No driver has OpenGL 99, so this window fails as one does on a computer without a graphics driver. The host
/// gets an error and goes on, and its window says why it is empty.
#[test]
fn a_window_without_opengl_fails_and_the_hosts_window_says_why() {
    let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
    let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
    let host = Host(unsafe {
        CreateWindowExW(0, class.as_ptr(), null_mut(), style, 0, 0, 400, 300, null_mut(), null_mut(), null_mut(), null_mut())
    });
    assert!(!host.0.is_null(), "the host window opens");
    let mut graphics = GraphicsConfig::default();
    graphics.gl_config.version = (99, 0);
    let settings = EguiWindowSettings::new().with_parent(&host).with_graphics_config(graphics);
    assert!(EguiWindow::create(settings, Nothing).is_err());

    let notice = crate::no_opengl::show(&host);
    assert!(notice.is_some());
    let mut text = [0; 200];
    let length = unsafe { GetWindowTextW(GetWindow(host.0, GW_CHILD), text.as_mut_ptr(), 200) };
    let text = String::from_utf16_lossy(&text[..usize::try_from(length).expect("a length")]);
    assert!(text.contains("needs OpenGL 3.2"), "the window says {text:?}");
    drop(notice);
    assert!(unsafe { GetWindow(host.0, GW_CHILD) }.is_null(), "the text goes with the editor");
    unsafe { DestroyWindow(host.0) };
}
