//! Keep the composited viewport anchored above Winc's status bar. A divider
//! drag or slide changes only the visible part of that surface.
use crate::native_view::{NativeView, Replay};
use crate::{badge::Surface, host};
use std::{
    cell::Cell,
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::HWND, System::LibraryLoader::GetModuleHandleW, UI::WindowsAndMessaging::*,
    },
    w,
};
use winit::window::Window;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Area {
    Overlay,
    Shared,
    Terminal,
    Resizing(u16),
    Maximized,
}
impl Area {
    pub fn controls(self, scale: f64) -> [i32; 2] {
        // Only the editor's system buttons belong to Winc. Keep the Run
        // actions in a single row even while the host changes its layout.
        // The second value is also used to locate the native tab strip.
        let px = |n: f64| (n * scale).round() as i32;
        match self {
            Self::Terminal => [0, px(36.)],
            Self::Maximized => [px(98.), px(46.) - px(6.)],
            Self::Resizing(progress) => {
                let fraction = f64::from(progress) / 1000.;
                let lerp = |a: i32, b: i32| a + (f64::from(b - a) * fraction).round() as i32;
                [lerp(0, px(98.)), lerp(px(36.), px(46.) - px(6.))]
            }
            Self::Overlay | Self::Shared => [0; 2],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Frame {
    Clean,
    Repaint,
    Replay(Replay),
    Retire(Replay),
}

pub struct Dock {
    pub hwnd: HWND,
    bounds: Cell<[i32; 4]>,
    browser: Cell<[i32; 2]>,
    inset: Cell<i32>,
    shift: Cell<i32>,
    frame: Cell<Frame>,
    sidebar: Cell<Option<(Instant, i32, i32, f64)>>,
    client: Cell<[i32; 2]>,
    host_change: Cell<Option<Instant>>,
    host_drag: Cell<Option<Instant>>,
    scale: Cell<f64>,
    area: Cell<Area>,
    grip: crate::splitter::Splitter,
}

// The two cards in Winc's header are separated by the same six logical
// pixels as the outer margin. Its full-height stripe is also present when
// the tree itself is scrolled, selected or displaying the search sidebar.
fn editor_start(pixels: &[u32], width: i32, rows: i32, scale: f64) -> i32 {
    let px = |n: f64| (n * scale).round() as i32;
    let margin = px(6.);
    let bg = pixels[px(2.) as usize] & 0xffffff;
    let is_gap = |x: i32| (0..rows).all(|y| (pixels[(y * width + x) as usize] & 0xffffff) == bg);
    let mut x = margin + 1;
    while x < width - margin {
        if !is_gap(x) {
            x += 1;
            continue;
        }
        let start = x;
        while x < width && is_gap(x) {
            x += 1
        }
        if (x - start - margin).abs() <= 1 && x < width && start > margin + 1 {
            return x;
        }
    }
    margin
}
pub fn resize(web: &NativeView, rect: [i32; 4]) -> bool {
    web.set_bounds(rect).is_ok()
}
// The compatibility overlay can extend past the host's client area.
fn backing_size(client: [i32; 2], monitor: [i32; 2]) -> [i32; 2] {
    let [width, room] = client;
    [
        width.max(monitor[0].min(4096)),
        room.max(monitor[1].min(2400)),
    ]
}
fn terminal_height(bottom: i32, height: i32, scale: f64) -> i32 {
    // Use the same surface for split, dragging and maximized layouts. Moving
    // and growing a layered HWND can display its old bitmap at the new top,
    // leaving a strip at the bottom until the compositor gets the next frame.
    (bottom - (6. * scale).round() as i32).max(height)
}
fn slide_offset(height: i32, scale: f64, share: f32) -> i32 {
    let travel = height + (6. * scale).round() as i32;
    (travel - (travel as f32 * share).round() as i32).clamp(0, height)
}
fn monitor_size(hwnd: HWND) -> [i32; 2] {
    use windows_sys::Win32::Graphics::Gdi::*;
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if !monitor.is_null() && GetMonitorInfoW(monitor, &mut info) != 0 {
            let r = info.rcMonitor;
            return [r.right - r.left, r.bottom - r.top];
        }
    }
    [0, 0]
}
impl Dock {
    pub fn mount(
        web: &NativeView,
        owner: isize,
        proxy: winit::event_loop::EventLoopProxy<String>,
    ) -> Option<Self> {
        if owner == 0
            || !host::image(host::pid(owner as HWND)).is_some_and(|p| {
                p.file_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case("winc.exe"))
            })
        {
            return None;
        }
        let hwnd = unsafe {
            let instance = GetModuleHandleW(null_mut());
            let name = w!("WincPythonRunViewport");
            let class = WNDCLASSW {
                lpfnWndProc: Some(DefWindowProcW),
                hInstance: instance,
                lpszClassName: name,
                ..Default::default()
            };
            RegisterClassW(&class);
            CreateWindowExW(
                // Give the viewport its own opaque composition surface. The
                // host's DC still exposes the native tab and toolbar to our
                // layout probes, without cutting holes in Run's title bar.
                WS_EX_NOPARENTNOTIFY | WS_EX_LAYERED,
                name,
                w!("Run"),
                WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                0,
                0,
                1,
                1,
                owner as HWND,
                null_mut(),
                instance,
                null(),
            )
        };
        if hwnd.is_null() {
            return None;
        }
        if unsafe { SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) } == 0 {
            unsafe { DestroyWindow(hwnd) };
            return None;
        }
        let _ = web.set_visible(false);
        if web.reparent(hwnd as isize).is_err() {
            unsafe {
                DestroyWindow(hwnd);
            }
            let _ = web.set_visible(true);
            return None;
        }
        Some(Self {
            hwnd,
            bounds: Cell::new([0; 4]),
            browser: Cell::new([0; 2]),
            inset: Cell::new(-1),
            shift: Cell::new(0),
            frame: Cell::new(Frame::Clean),
            sidebar: Cell::new(None),
            client: Cell::new([0; 2]),
            host_change: Cell::new(None),
            host_drag: Cell::new(None),
            scale: Cell::new(0.),
            area: Cell::new(Area::Overlay),
            grip: crate::splitter::Splitter::new(web.hwnd(), proxy),
        })
    }
    // GetDC can return the cleared or stretched previous frame while Winc
    // repaints after a host resize. Preserve the last measured separator.
    // Dragging just the sidebar or the Run divider never starts this hold.
    pub fn host_transition(&self) {
        self.host_change.set(Some(Instant::now()));
    }
    pub fn settling(&self) -> bool {
        self.host_change
            .get()
            .is_some_and(|t| t.elapsed() < Duration::from_millis(420))
    }
    fn editor_x(&self, width: i32, scale: f64, refresh: bool) -> i32 {
        let px = |n: f64| (n * scale).round() as i32;
        let old = self.sidebar.get();
        if self.settling()
            && let Some((_, x, _, old_scale)) = old
        {
            return ((x as f64 * scale / old_scale).round() as i32)
                .clamp(px(6.), (width - px(265.)).max(px(6.)));
        }
        let cache = if refresh { 16 } else { 75 };
        if let Some((at, x, w, s)) = old
            && width == w
            && scale == s
            && at.elapsed() < Duration::from_millis(cache)
        {
            return x;
        }
        let scan = (width - px(265.)).max(px(12.)).min(width);
        let rows = px(18.);
        let owner = unsafe { GetParent(self.hwnd) };
        let x = if scan > px(12.) {
            Surface::sample(owner, 0, px(14.), scan, rows)
                .and_then(|mut band| {
                    let pixels = band.pixels();
                    // A blank header contains no information about the tree.
                    if pixels.iter().all(|p| p & 0xffffff == pixels[0] & 0xffffff) {
                        None
                    } else {
                        Some(editor_start(pixels, scan, rows, scale))
                    }
                })
                .unwrap_or_else(|| old.map_or(px(6.), |v| v.1))
        } else {
            px(6.)
        };
        self.sidebar.set(Some((Instant::now(), x, width, scale)));
        x
    }
    fn host_captured(owner: HWND) -> bool {
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let thread = unsafe { GetWindowThreadProcessId(owner, null_mut()) };
        thread != 0
            && unsafe { GetGUIThreadInfo(thread, &mut info) } != 0
            && info.hwndCapture == owner
    }
    fn update_host_drag(&self, owner: HWND, width: i32, bottom: i32) -> bool {
        let captured = Self::host_captured(owner) && self.client.get() == [width, bottom];
        if captured {
            self.host_drag.set(Some(Instant::now()));
            return true;
        }
        self.host_drag
            .get()
            .is_some_and(|at| at.elapsed() < Duration::from_millis(180))
    }
    pub fn host_dragging(&self) -> bool {
        self.host_drag
            .get()
            .is_some_and(|at| at.elapsed() < Duration::from_millis(180))
    }
    pub fn layout(
        &self,
        web: &NativeView,
        [width, bottom, room]: [i32; 3],
        height: i32,
        scale: f64,
        area: Area,
    ) {
        let previous = self.client.replace([width, bottom]);
        if previous != [0; 2] && previous != [width, bottom] {
            self.host_transition();
        }
        let owner = unsafe { GetParent(self.hwnd) };
        let host_drag = self.update_host_drag(owner, width, bottom);
        let previous_left = self.sidebar.get().map(|(_, x, w, s)| (x, w, s));
        let left = self
            .sidebar
            .get()
            .filter(|&(_, _, w, s)| {
                matches!(area, Area::Shared | Area::Resizing(_)) && w == width && s == scale
            })
            .map_or_else(|| self.editor_x(width, scale, host_drag), |(_, x, _, _)| x);
        if previous == [width, bottom]
            && previous_left.is_some_and(|(x, w, s)| w == width && s == scale && x != left)
        {
            self.host_drag.set(Some(Instant::now()));
        }
        // Keep one physical pixel of the native card edge available for
        // measuring the two rounded corners during divider drags.
        let width =
            (width - left - (6. * scale).round() as i32 - i32::from(area != Area::Overlay)).max(1);
        let owner = unsafe { GetParent(self.hwnd) };
        let monitor = monitor_size(owner);
        let size = if area == Area::Overlay {
            backing_size([width, room], monitor)
        } else {
            [width.max(monitor[0].min(4096)), terminal_height(bottom, height, scale)]
        };
        let rect = [left, bottom - size[1], width, size[1]];
        let previous = self.inset.get();
        let same_surface = self.bounds.get() == rect
            && self.scale.get() == scale
            && self.shift.get() == 0;
        let moving_divider = area == Area::Shared && self.area.get() == area;
        self.place_surface(web, rect, height, scale, size, area);
        if self.frame.get() == Frame::Repaint
            && matches!(area, Area::Shared | Area::Resizing(_))
            && let Some(replay) =
                web.prepare_resize(size, same_surface.then_some(previous), moving_divider)
        {
            // A shrinking region retains the excluded pixels in the layered
            // window. Paint over the retiring header *before* clipping it
            // away, so a later expansion cannot reveal a second title.
            let shrinking = self.inset.get() > previous && previous >= 0 && self.shift.get() == 0;
            self.frame.set(if shrinking { Frame::Retire(replay) } else { Frame::Replay(replay) });
        }
    }
    pub fn place(
        &self,
        web: &NativeView,
        rect: [i32; 4],
        height: i32,
        scale: f64,
        host_divider: bool,
    ) {
        let area = if host_divider {
            Area::Shared
        } else {
            Area::Overlay
        };
        self.place_surface(web, rect, height, scale, [rect[2], rect[3]], area);
    }
    fn place_surface(
        &self,
        web: &NativeView,
        rect: [i32; 4],
        height: i32,
        scale: f64,
        size: [i32; 2],
        area: Area,
    ) {
        let [left, top, width, room] = rect;
        let inset = (room - height).max(0);
        let reflow = self.browser.get() != size || self.scale.get() != scale;
        let same_area = self.area.replace(area) == area;
        if same_area && !reflow && self.bounds.get() == rect && self.inset.get() == inset {
            return;
        }
        if reflow && resize(web, [0, 0, size[0], size[1]]) {
            self.browser.set(size);
            self.shift.set(0);
            self.scale.set(scale);
        }
        let old_bounds = self.bounds.get();
        let horizontal = old_bounds[1] == rect[1]
            && old_bounds[3] == rect[3]
            && (old_bounds[0] != rect[0] || old_bounds[2] != rect[2]);
        self.inset.set(inset);
        let bottom_clip = (size[1] - room).max(0);
        let host_divider = area != Area::Overlay;
        if host_divider {
            self.grip.hide();
        } else {
            self.grip.place(width, inset, scale);
        }
        let [right, header] = area.controls(scale);
        web.clip(inset, width, right, header, bottom_clip);
        let prepared = horizontal && !reflow;
        if prepared {
            web.present_frame();
        }
        let moved = if old_bounds != rect {
            // The native child presents its own complete bitmap. Copying
            // stale pixels during simultaneous move/resize produces ghosts.
            let mut flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER;
            if !horizontal {
                flags |= SWP_NOZORDER | SWP_NOCOPYBITS;
            }
            if unsafe { SetWindowPos(self.hwnd, null_mut(), left, top, width, room, flags) } != 0 {
                self.bounds.set(rect);
                true
            } else {
                false
            }
        } else {
            true
        };
        self.frame.set(if prepared && moved { Frame::Clean } else { Frame::Repaint });
    }
    pub fn controls(&self) -> [i32; 2] {
        if matches!(self.area.get(), Area::Resizing(_)) {
            // Only the intersection with the stationary system buttons
            // belongs to Winc. Never move their cutout down with Run.
            let [right, header] = Area::Maximized.controls(self.scale.get());
            return [right, (header - self.inset()).max(0)];
        }
        self.area.get().controls(self.scale.get())
    }
    // Keep the console at its final size. Only move the child surface and
    // clip its visible portion, so logs, input and search never reflow.
    pub fn slide(&self, web: &NativeView, height: i32, share: f32) {
        self.translate(web, slide_offset(height, self.scale.get(), share));
    }
    pub fn translate(&self, web: &NativeView, dy: i32) {
        if self.shift.get() == dy {
            return;
        }
        let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOCOPYBITS;
        if unsafe { SetWindowPos(web.hwnd(), null_mut(), 0, dy, 0, 0, flags) } != 0 {
            let old = self.shift.replace(dy);
            let height = self.bounds.get()[3] - self.inset.get();
            if dy == 0 || old >= height {
                self.frame.set(Frame::Repaint);
            } else if self.frame.get() == Frame::Clean {
                self.frame.set(Frame::Replay(Replay::Bitmap));
            }
        }
    }
    pub fn before_clip(&self, web: &NativeView) {
        if let Frame::Retire(mode) = self.frame.get() {
            self.frame.set(Frame::Clean);
            web.present_motion_frame(mode);
        }
    }
    // Apply the window region before painting, or GDI will clip newly
    // uncovered rows against the previous frame's region.
    pub fn present(&self, web: &NativeView) {
        match self.frame.replace(Frame::Clean) {
            Frame::Repaint => web.present_frame(),
            Frame::Replay(mode) | Frame::Retire(mode) => web.present_motion_frame(mode),
            Frame::Clean => {}
        }
    }
    pub fn inset(&self) -> i32 {
        self.inset.get().max(0) + self.shift.get()
    }
    pub fn placed(&self) -> bool {
        self.bounds.get()[3] > 0
    }
    // Both windows share an input queue through the child relationship.
    // Never activate a background editor or take focus from another panel.
    pub fn return_focus(&self) {
        unsafe {
            let owner = GetParent(self.hwnd);
            let mut info = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            let thread = GetWindowThreadProcessId(self.hwnd, null_mut());
            if !owner.is_null()
                && thread != 0
                && GetGUIThreadInfo(thread, &mut info) != 0
                && info.hwndActive == owner
                && (info.hwndFocus == self.hwnd || IsChild(self.hwnd, info.hwndFocus) != 0)
            {
                windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus(owner);
            }
        }
    }
    pub fn show(&self, web: &NativeView, visible: bool) {
        if visible {
            let _ = web.set_visible(true);
            let flags = SWP_NOSIZE
                | SWP_NOMOVE
                | SWP_NOACTIVATE
                | SWP_NOOWNERZORDER
                | SWP_SHOWWINDOW;
            unsafe {
                SetWindowPos(self.hwnd, null_mut(), 0, 0, 0, 0, flags);
            }
            web.present_frame();
        } else {
            self.return_focus();
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
            let _ = web.set_visible(false);
        }
    }
    pub fn release(&self, web: &NativeView, w: &Window) -> bool {
        if web.reparent(host::raw(w) as isize).is_err() {
            return false;
        }
        web.clip(0, 0, 0, 0, 0);
        let size = w.inner_size();
        resize(web, [0, 0, size.width as i32, size.height as i32]);
        let _ = web.set_visible(true);
        true
    }
    pub fn visible(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd) != 0 }
    }
    pub fn activate(&self) {
        unsafe {
            let root = GetAncestor(self.hwnd, GA_ROOT);
            if !root.is_null() && GetForegroundWindow() != root {
                SetForegroundWindow(root);
            }
        }
    }
}
impl Drop for Dock {
    fn drop(&mut self) {
        if unsafe { IsWindow(self.hwnd) != 0 } && host::pid(self.hwnd) == std::process::id() {
            unsafe {
                DestroyWindow(self.hwnd);
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dragging_and_sliding_never_resize_the_composited_surface() {
        for scale in [0.75, 1., 1.25, 1.5, 2.] {
            let px = |v: f64| (v * scale).round() as i32;
            let bottom = px(1040.) - px(26.);
            let full = bottom - px(6.);
            for height in [1, px(160.), px(407.), px(407.) + 11, px(657.), full] {
                let backing = terminal_height(bottom, height, scale);
                assert_eq!(backing, full);
                let top = bottom - backing;
                let inset = backing - height;
                assert_eq!(top + inset, bottom - height);
                assert_eq!(slide_offset(height, scale, 0.), height);
                assert_eq!(slide_offset(height, scale, 1.), 0);
                for share in [0., 0.2, 0.7, 0.3, 0.99, 1.] {
                    let shift = slide_offset(height, scale, share);
                    let visible = backing - inset - shift;
                    assert!((0..=height).contains(&visible));
                    assert_eq!(top + inset + shift + visible, bottom);
                }
            }
        }
    }
    #[test]
    fn only_maximized_layout_reserves_the_editor_system_buttons() {
        for scale in [0.75, 1., 1.25, 1.5, 2.] {
            let px = |n: f64| (n * scale).round() as i32;
            assert_eq!(Area::Shared.controls(scale), [0; 2]);
            assert_eq!(Area::Overlay.controls(scale), [0; 2]);
            assert_eq!(Area::Terminal.controls(scale), [0, px(36.)]);
            let [right, header] = Area::Maximized.controls(scale);
            assert_eq!(right, px(98.));
            assert_eq!(header + px(6.), px(46.));
            assert_eq!(Area::Resizing(0).controls(scale), Area::Terminal.controls(scale));
            assert_eq!(Area::Resizing(1000).controls(scale), [right, header]);
            assert!((0..right).contains(&Area::Resizing(500).controls(scale)[0]));
        }
    }
    #[test]
    fn maximization_reuses_the_webview_and_keeps_the_bottom_edge() {
        let monitor = [1920, 1080];
        for (w, h) in [(1280, 820), (1920, 1040), (1280, 820)] {
            let size = super::backing_size([w - 309, h - 73], monitor);
            assert_eq!(size, monitor);
            let top = h - 26 - size[1];
            assert_eq!(top + size[1] - 644, h - 26 - 644);
        }
        assert_eq!(super::backing_size([999, 700], [0, 0]), [999, 700]);
        assert_eq!(
            super::backing_size([5000, 1750], [7680, 4320]),
            [5000, 2400]
        );
    }
    #[test]
    fn follows_sidebar_without_relying_on_theme_or_file_names() {
        for scale in [1., 1.25, 1.5, 2.] {
            let px = |n: f64| (n * scale).round() as usize;
            let w = px(820.);
            let mut band = vec![0x1e1f22; w * 18];
            for row in band.chunks_mut(w) {
                row[..px(6.)].fill(0x15171c);
            }
            assert_eq!(editor_start(&band, w as i32, 18, scale), px(6.) as i32);
            for row in band.chunks_mut(w) {
                row[px(311.)..px(317.)].fill(0x15171c);
            }
            assert_eq!(editor_start(&band, w as i32, 18, scale), px(317.) as i32);
        }
    }
}
