//! Native capture on a separate grip coalesces motion to the latest position.
use crate::host;
use std::{
    cell::{Cell, RefCell},
    ptr::{null, null_mut},
};
use windows_sys::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    w,
};
use winit::event_loop::EventLoopProxy;

struct State {
    hwnd: HWND,
    proxy: EventLoopProxy<String>,
    offset: Option<i32>,
    pending: Option<i32>,
}
thread_local! {
    static GRIP_COLOR:Cell<u32> = const {Cell::new(0x001e1b1a)};
    static DRAG:RefCell<Option<State>> = const {RefCell::new(None)};
}
pub fn set_color([r, g, b]: [u8; 3]) {
    GRIP_COLOR.set(u32::from_le_bytes([r, g, b, 0]));
    DRAG.with(|state| {
        if let Some(drag) = state.borrow().as_ref() {
            unsafe {
                InvalidateRect(drag.hwnd, null(), 0);
            }
        }
    });
}
pub fn dragging() -> bool {
    DRAG.with(|s| {
        s.borrow()
            .as_ref()
            .is_some_and(|state| state.offset.is_some())
    })
}
pub fn take_height() -> Option<i32> {
    DRAG.with(|state| state.borrow_mut().as_mut()?.pending.take())
}
fn resize(hwnd: HWND, y: i32) {
    let viewport = unsafe { GetParent(GetParent(hwnd)) };
    let Some([_, vt, _, ph]) = host::rect(viewport) else {
        return;
    };
    let Some([_, grip_top, _, _]) = host::rect(hwnd) else {
        return;
    };
    let y = y + grip_top - vt;
    let scale = host::scale(hwnd as isize);
    DRAG.with(|s| {
        if let Some(state) = s.borrow_mut().as_mut()
            && let Some(offset) = state.offset
        {
            let height = ((ph - y + offset) as f64 / scale).round() as i32;
            if state.pending.replace(height).is_none() {
                let _ = state.proxy.send_event("splitter".into());
            }
        }
    });
}
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let y = (lp >> 16) as i16 as i32;
    unsafe {
        match msg {
            WM_LBUTTONDOWN => {
                SetCapture(hwnd);
                DRAG.with(|s| {
                    if let Some(state) = s.borrow_mut().as_mut() {
                        state.offset = Some(y)
                    }
                });
                0
            }
            WM_MOUSEMOVE | WM_LBUTTONUP if GetCapture() == hwnd => {
                if wp & 1 != 0 || msg == WM_LBUTTONUP {
                    resize(hwnd, y)
                }
                if msg == WM_LBUTTONUP {
                    ReleaseCapture();
                }
                0
            }
            WM_CAPTURECHANGED => {
                DRAG.with(|s| {
                    if let Some(state) = s.borrow_mut().as_mut() {
                        state.offset = None
                    }
                });
                0
            }
            WM_CANCELMODE => {
                if GetCapture() == hwnd {
                    ReleaseCapture();
                }
                0
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let brush = GetStockObject(DC_BRUSH);
                SetDCBrushColor(dc, GRIP_COLOR.get());
                FillRect(dc, &ps.rcPaint, brush);
                EndPaint(hwnd, &ps);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}
pub struct Splitter(HWND);
impl Splitter {
    pub fn new(parent: HWND, proxy: EventLoopProxy<String>) -> Self {
        unsafe {
            let instance = GetModuleHandleW(null_mut());
            let name = w!("WincPythonRunSplitter");
            let class = WNDCLASSW {
                lpfnWndProc: Some(proc),
                hInstance: instance,
                lpszClassName: name,
                hCursor: LoadCursorW(null_mut(), IDC_SIZENS),
                ..Default::default()
            };
            RegisterClassW(&class);
            let hwnd = CreateWindowExW(
                WS_EX_NOPARENTNOTIFY,
                name,
                w!("Run"),
                WS_CHILD | WS_CLIPSIBLINGS,
                0,
                0,
                1,
                1,
                parent,
                null_mut(),
                instance,
                null(),
            );
            if !hwnd.is_null() {
                DRAG.with(|s| {
                    *s.borrow_mut() = Some(State {
                        hwnd,
                        proxy,
                        offset: None,
                        pending: None,
                    })
                });
            }
            Self(hwnd)
        }
    }
    pub fn hide(&self) {
        if !self.0.is_null() {
            unsafe {
                ShowWindow(self.0, SW_HIDE);
            }
        }
    }
    pub fn place(&self, width: i32, inset: i32, scale: f64) {
        if !self.0.is_null() {
            // The native grip is opaque. Leave the two arcs to the WebView's
            // transparent drag handle, even at Winc's maximum UI zoom (200%).
            let margin = ((20. * scale).ceil() as i32).min((width - 1).max(0) / 2);
            unsafe {
                SetWindowPos(
                    self.0,
                    HWND_TOP,
                    margin,
                    inset,
                    (width - 2 * margin).max(1),
                    (5. * scale).round() as i32,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
    }
}
impl Drop for Splitter {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                if IsWindow(self.0) != 0 {
                    DestroyWindow(self.0);
                }
            }
            DRAG.with(|s| *s.borrow_mut() = None);
        }
    }
}
