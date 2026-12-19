//! Winc renders a red stop square while a background command is in flight.
//! Once loaded, a panel can handle its own toggle without starting a command.
//! Present the switch only while the matching native button is present.
use crate::host;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use winit::event_loop::EventLoopProxy;
thread_local! {
    static TOGGLE: std::cell::RefCell<Option<EventLoopProxy<String>>> = const {std::cell::RefCell::new(None)};
}
unsafe extern "system" fn button_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
        WM_NOTIFY if lp != 0 => {
            use windows_sys::Win32::UI::Controls::{NMHDR, TTN_SHOW};
            // NMHDR is valid until this synchronous notification returns.
            let note = unsafe { &*(lp as *const NMHDR) };
            if note.code == TTN_SHOW && unsafe { GetWindow(note.hwndFrom, GW_OWNER) } == hwnd {
                return Tip::place_above(hwnd, note.hwndFrom);
            }
            0
        }
        WM_LBUTTONUP => {
            TOGGLE.with(|slot| {
                if let Some(proxy) = slot.borrow().as_ref() {
                    let op = match unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } {
                        1 => r#"{"op":"terminal"}"#,
                        2 => r#"{"op":"git"}"#,
                        _ => r#"{"op":"toggle"}"#,
                    };
                    let _ = proxy.send_event(op.into());
                }
            });
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

use std::{
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{Foundation::*, Graphics::Gdi::*, UI::WindowsAndMessaging::*},
    w,
};

pub(crate) struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    data: *mut u32,
    width: i32,
    height: i32,
}
impl Surface {
    pub(crate) fn new(width: i32, height: i32) -> Option<Self> {
        if width <= 0 || height <= 0 {
            return None;
        }
        let mut info = BITMAPINFO::default();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = width;
        info.bmiHeader.biHeight = -height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            if dc.is_null() {
                return None;
            }
            let mut data = null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut data, null_mut(), 0);
            if bitmap.is_null() {
                DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bitmap);
            Some(Self {
                dc,
                bitmap,
                old,
                data: data.cast(),
                width,
                height,
            })
        }
    }
    pub(crate) fn sample(owner: HWND, x: i32, y: i32, w: i32, h: i32) -> Option<Self> {
        if owner.is_null() || x < 0 || y < 0 || w > 32768 || h > 32768 {
            return None;
        }
        let mut surface = Self::new(w, h)?;
        surface.capture(owner, x, y).then_some(surface)
    }
    pub(crate) fn capture(&mut self, owner: HWND, x: i32, y: i32) -> bool {
        if owner.is_null() || x < 0 || y < 0 {
            return false;
        }
        unsafe {
            let src = GetDC(owner);
            if src.is_null() {
                return false;
            }
            let ok = BitBlt(self.dc, 0, 0, self.width, self.height, src, x, y, SRCCOPY);
            ReleaseDC(owner, src);
            if ok == 0 {
                return false;
            }
            GdiFlush();
        }
        true
    }
    pub(crate) fn pixels(&mut self) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.data, (self.width * self.height) as usize) }
    }
    pub(crate) fn dc(&self) -> HDC {
        self.dc
    }
    pub(crate) fn present(&self, target: HDC) -> bool {
        unsafe {
            BitBlt(
                target,
                0,
                0,
                self.width,
                self.height,
                self.dc,
                0,
                0,
                SRCCOPY,
            ) != 0
        }
    }
}
impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

// Match run.svg by its vertical stroke, its two diagonals and the empty
// interior. Sample only the plugin area at the right of this Winc status bar.
// The sample lives in memory for this check only. Never guess a fixed slot:
// other modules, the current file type and the user's settings move it.
#[derive(PartialEq, Eq)]
struct NativeGlyph {
    right: i32,
    bottom: i32,
    size: i32,
    bg: u32,
    fg: u32,
    pixels: Vec<u32>,
}

fn native_glyph(pixels: &[u32], width: i32, size: i32, scale: f64) -> Option<NativeGlyph> {
    let (right, _, bg, fg) = aligned_glyph(pixels, width, size, scale)
        .or_else(|| locate_pixels(pixels, width, size, scale))?;
    // Keep the original rasterization, including its antialiasing and
    // physical-pixel position. Never resize or redraw the native triangle.
    let left = width - right - size / 2;
    if left < 0 || left + size > width {
        return None;
    }
    let pixels = (0..size)
        .flat_map(|y| {
            let start = (y * width + left) as usize;
            pixels[start..start + size as usize]
                .iter()
                .map(|p| p & 0xffffff)
        })
        .collect();
    Some(NativeGlyph {
        right,
        bottom: (13. * scale).round() as i32,
        size,
        bg,
        fg,
        pixels,
    })
}

fn locate(owner: HWND, w: i32, h: i32, scale: f64) -> Option<NativeGlyph> {
    let px = |n: f64| (n * scale).round() as i32;
    let width = px(310.).min(w);
    let height = px(22.);
    let bottom = px(13.);
    let mut surface = Surface::sample(owner, w - width, h - bottom - height / 2, width, height)?;
    native_glyph(surface.pixels(), width, height, scale)
}
// The host uses a 16px SVG slot between two asymmetric gaps. Identify
// the rounded SVG or the smaller legacy text button by its ink and blank
// center. Never attach to a neighboring lock, clock, or notification bell.
fn aligned_glyph(pixels: &[u32], w: i32, h: i32, scale: f64) -> Option<(i32, i32, u32, u32)> {
    let px = |n: f64| (n * scale).round() as i32;
    if w < px(80.) || h < px(18.) || pixels.len() != (w * h) as usize {
        return None;
    }
    let at = |x: i32, y: i32| pixels[(x + y * w) as usize] & 0xffffff;
    let mid = h / 2;
    let band = px(7.);
    let back = at(w - px(3.), mid);
    let contrast = |c: u32| ((c >> 8 & 255) as i32 - (back >> 8 & 255) as i32).abs();
    let ink = |x: i32, y: i32| contrast(at(x, y)) >= 31;
    let column = |x: i32| (mid - band..=mid + band).any(|y| ink(x, y));
    let mut x = px(10.);
    while x < w - px(62.) {
        if !column(x) {
            x += 1;
            continue;
        }
        let a = x;
        while x < w - px(54.) && column(x) {
            x += 1;
        }
        let b = x - 1;
        let width = x - a;
        if width < px(6.)
            || width > px(14.)
            || (a - px(6.)..a).any(column)
            || (x..x + px(6.)).any(column)
        {
            continue;
        }
        let left_edge = |y| ink(a, y) || ink(a + 1, y);
        let Some(top) = (mid - band..mid).find(|&y| left_edge(y)) else {
            continue;
        };
        let Some(bottom) = (mid..=mid + band).rfind(|&y| left_edge(y)) else {
            continue;
        };
        let height = bottom - top + 1;
        if height < px(7.)
            || height > px(16.)
            || (height - width).abs() > px(3.)
            || !(top..=bottom).all(left_edge)
        {
            continue;
        }
        let center = (top + bottom) / 2;
        let mx = (a + b) / 2;
        if (center - mid).abs() > px(2.)
            || ink(mx, center)
            || (width >= px(8.) && ink(mx - 1, center))
            || ink(b, top + 1)
            || ink(b, bottom - 1)
        {
            continue;
        }
        let edge =
            |x: i32, y: i32| ((y - px(1.)).max(0)..=(y + px(1.)).min(h - 1)).any(|j| ink(x, j));
        if !edge(b, center) || !edge(mx, (top + center) / 2) || !edge(mx, (bottom + center) / 2) {
            continue;
        }
        let fg = (top..=bottom)
            .flat_map(|y| (a..=b).map(move |x| at(x, y)))
            .max_by_key(|&c| contrast(c))?;
        return Some((w - (a + b + 1) / 2, px(13.), back, fg));
    }
    None
}
fn locate_pixels(
    pixels: &[u32],
    width: i32,
    height: i32,
    scale: f64,
) -> Option<(i32, i32, u32, u32)> {
    let px = |n: f64| (n * scale).round() as i32;
    let bottom = px(13.);
    let at = |x: i32, y: i32| -> i32 {
        if x < 0 || x >= width || y < 0 || y >= height {
            return 0;
        }
        ((pixels[(x + y * width) as usize] >> 8) & 255) as i32
    };
    let mut best = 0;
    let mut point = None;
    for cy in height / 2 - px(1.)..=height / 2 + px(1.) {
        for cx in px(9.)..width - px(60.) {
            let sample = |x: f64, y: f64| at(cx + px(x), cy + px(y));
            let bg = sample(-2., 0.);
            let ink = |x: f64, y: f64| (sample(x, y) - bg).abs();
            let vertical = |y: f64| ink(-5., y).max(ink(-5.75, y));
            // Winc's History clock also has a bright upper and lower arc.
            // Require a continuous back edge and an empty center so its
            // rim and hands cannot stand in for a hidden Run button.
            if vertical(0.) < 34
                || (1..=4).any(|dy| vertical(-(dy as f64)) < 34 || vertical(dy as f64) < 34)
            {
                continue;
            }
            if [
                (-8., 0.),
                (-1., 0.),
                (0., 0.),
                (0., -1.),
                (0., 1.),
                (2., 0.),
                (-2., -3.),
                (-2., 3.),
                (4., -5.),
                (4., 5.),
                (0., -8.),
                (0., 8.),
            ]
            .into_iter()
            .any(|(x, y)| ink(x, y) > 24)
            {
                continue;
            }
            let mut score = 0;
            for x in [-3., -1., 1., 3., 5.] {
                let y = (7. - x) * 0.57;
                for sign in [-1., 1.] {
                    let edge = ink(x, sign * y)
                        .max(ink(x, sign * y - 0.7))
                        .max(ink(x, sign * y + 0.7));
                    if edge >= 34 {
                        score += 1;
                    }
                }
            }
            if score >= 9 {
                let weight = score * 200 + vertical(0.) + vertical(4.) + vertical(-4.)
                    - (cy - height / 2).abs() * 20;
                if weight > best {
                    best = weight;
                    let pixel = |x: i32, y: i32| pixels[(x + y * width) as usize] & 0xffffff;
                    let back = pixel(cx, (cy + px(9.)).min(height - 1));
                    let stroke = if ink(-5., 0.) > ink(-5.75, 0.) {
                        -5.
                    } else {
                        -5.75
                    };
                    point = Some((
                        width - cx,
                        bottom + height / 2 - cy,
                        back,
                        pixel(cx + px(stroke), cy),
                    ))
                }
            }
        }
    }
    point
}

// Small supersampled rounded square, thin play outline and live dot.
// UpdateLayeredWindow consumes premultiplied BGRA pixels.
fn rounded_play(x: f64, y: f64) -> bool {
    // Equilateral centerline with circular joins. The optical center of a
    // right-pointing triangle is slightly left of its bounding-box center.
    let y = y.abs();
    const LEFT: f64 = -4.10;
    const RIGHT: f64 = 5.18;
    const HALF: f64 = 5.35;
    const SPAN: f64 = RIGHT - LEFT;
    let t = (((x - LEFT) * SPAN + (HALF - y) * HALF) / (SPAN * SPAN + HALF * HALF)).clamp(0., 1.);
    let side = (x - LEFT - SPAN * t).hypot(y - HALF + HALF * t);
    let back = (x - LEFT).hypot((y - HALF).max(0.));
    (x < LEFT || y > (RIGHT - x) * HALF / SPAN) && (0.58..=1.94).contains(&side.min(back))
}
const DEFAULT_ACCENT: [u8; 3] = [53, 116, 240];
fn tile(size: i32, open: bool, running: bool, accent: [u8; 3]) -> Option<Surface> {
    let mut tile = Surface::new(size, size)?;
    for (i, p) in tile.pixels().iter_mut().enumerate() {
        let mut sum = [0u32; 4];
        for sy in 0..4 {
            for sx in 0..4 {
                let coord =
                    |v: i32, s: i32| (v as f64 + (s as f64 + 0.5) / 4.) * 22. / size as f64 - 11.;
                let x = coord(i as i32 % size, sx);
                let y = coord(i as i32 / size, sy);
                let dot = (x - 6.).powi(2) + (y + 6.).powi(2) <= 3.0f64.powi(2);
                let corner = (x.abs() - 6.).max(0.).powi(2) + (y.abs() - 6.).max(0.).powi(2);
                let outline = rounded_play(x, y);
                let rgb = if running && dot {
                    [93, 182, 110]
                } else if outline {
                    if open {
                        [250, 252, 255]
                    } else {
                        [255, 255, 255]
                    }
                } else if open && corner <= 25. {
                    accent.map(u32::from)
                } else {
                    // A nonzero alpha keeps the whole button clickable, including
                    // the hollow center and the space around the green dot.
                    sum[3] += 2;
                    continue;
                };
                for j in 0..3 {
                    sum[j] += rgb[j]
                }
                sum[3] += 255;
            }
        }
        *p = (sum[3] / 16) << 24 | (sum[0] / 16) << 16 | (sum[1] / 16) << 8 | (sum[2] / 16);
    }
    Some(tile)
}
// Copy the native idle tile exactly. The selected state recolors the
// same antialiased pixels and draws the accent behind them. The gap and
// glyph position are identical to the cold native button.
fn status_tile(glyph: &NativeGlyph, open: bool, running: bool, accent: [u8; 3]) -> Option<Surface> {
    let size = glyph.size;
    let mut result = Surface::new(size, size)?;
    let [r, g, b] = accent;
    let accent = u32::from_be_bytes([0, r, g, b]);
    let channel = |p: u32, shift: u32| ((p >> shift) & 255) as f64;
    let mix = |a: u32, b: u32, alpha: f64| {
        [0, 8, 16].into_iter().fold(0, |out, shift| {
            let value = channel(a, shift) * alpha + channel(b, shift) * (1.0 - alpha);
            out | ((value.round() as u32) << shift)
        })
    };
    let contrast: f64 = [0, 8, 16]
        .into_iter()
        .map(|s| (channel(glyph.fg, s) - channel(glyph.bg, s)).powi(2))
        .sum();
    for (i, px) in result.pixels().iter_mut().enumerate() {
        let x = (i as i32 % size) as f64 * 22. / size as f64 - 11. + 11. / size as f64;
        let y = (i as i32 / size) as f64 * 22. / size as f64 - 11. + 11. / size as f64;
        let src = glyph.pixels[i];
        let color = if open {
            let corner = (x.abs() - 6.).max(0.).powi(2) + (y.abs() - 6.).max(0.).powi(2);
            let background = mix(accent, glyph.bg, (5.5 - corner.sqrt()).clamp(0., 1.));
            let alpha: f64 = [0, 8, 16]
                .into_iter()
                .map(|s| {
                    (channel(src, s) - channel(glyph.bg, s))
                        * (channel(glyph.fg, s) - channel(glyph.bg, s))
                })
                .sum();
            mix(
                0xfafcff,
                background,
                (alpha / contrast.max(1.)).clamp(0., 1.),
            )
        } else {
            src
        };
        let dot = if running {
            (3.5 - (x - 6.).hypot(y + 6.)).clamp(0., 1.)
        } else {
            0.
        };
        *px = 0xff000000 | mix(0x5db66e, color, dot);
    }
    Some(result)
}
pub fn app_icon() -> Option<winit::window::Icon> {
    let mut image = tile(64, true, false, DEFAULT_ACCENT)?;
    let mut rgba = Vec::with_capacity(64 * 64 * 4);
    for pixel in image.pixels() {
        let [b, g, r, a] = pixel.to_le_bytes();
        if a <= 2 {
            rgba.extend([0, 0, 0, 0]);
            continue;
        }
        let straight = |c: u8| ((c as u32 * 255) / (a as u32)).min(255) as u8;
        rgba.extend([straight(r), straight(g), straight(b), a]);
    }
    winit::window::Icon::from_rgba(rgba, 64, 64).ok()
}
// The custom switch receives the hover instead of Winc. Use a real native
// tooltip so the description can extend over the docked WebView without
// activating either window. The static UTF-16 strings outlive the control.
struct Tip(HWND);
impl Tip {
    // Default placement below the mouse can put the entire tooltip behind
    // the taskbar on a maximized Winc window.
    fn place_above(button: HWND, tooltip: HWND) -> LRESULT {
        let Some([x, y, w, _]) = host::rect(button) else {
            return 0;
        };
        let Some([_, _, tw, th]) = host::rect(tooltip) else {
            return 0;
        };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        unsafe {
            let monitor = MonitorFromWindow(button, MONITOR_DEFAULTTONEAREST);
            if GetMonitorInfoW(monitor, &mut info) == 0 {
                return 0;
            }
            let area = info.rcWork;
            let left = (x + (w - tw) / 2).min(area.right - tw).max(area.left);
            let top = (y - th - (w / 3).max(4))
                .min(area.bottom - th)
                .max(area.top);
            SetWindowPos(
                tooltip,
                HWND_TOPMOST,
                left,
                top,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOSIZE,
            ) as isize
        }
    }
    fn new(button: HWND) -> Self {
        use windows_sys::Win32::UI::Controls::*;
        unsafe {
            InitCommonControls();
            let tip = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                TOOLTIPS_CLASSW,
                null(),
                WS_POPUP | TTS_ALWAYSTIP | TTS_NOPREFIX,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                button,
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            let tooltip = Self(tip);
            if !tip.is_null() {
                SetWindowTheme(tip, w!("DarkMode_Explorer"), null());
                SendMessageW(tip, TTM_SETTIPBKCOLOR, 0x363330, 0);
                SendMessageW(tip, TTM_SETTIPTEXTCOLOR, 0xf1eeeb, 0);
                let pad = RECT {
                    left: 5,
                    top: 3,
                    right: 5,
                    bottom: 3,
                };
                SendMessageW(tip, TTM_SETMARGIN, 0, &pad as *const _ as isize);
                tooltip.describe(button, false, false, TTM_ADDTOOLW);
                SendMessageW(tip, TTM_SETDELAYTIME, TTDT_INITIAL as usize, 400);
                SendMessageW(tip, TTM_SETDELAYTIME, TTDT_AUTOPOP as usize, 6500);
            }
            tooltip
        }
    }
    fn describe(&self, button: HWND, open: bool, running: bool, msg: u32) {
        use windows_sys::Win32::UI::Controls::*;
        if self.0.is_null() {
            return;
        }
        let text = match unsafe { GetWindowLongPtrW(button, GWLP_USERDATA) } {
            1 => w!("切换到终端"),
            2 => w!("切换到 Git"),
            _ => match (open, running) {
                (true, true) => w!("收起 Run 窗口  (状态栏 Run 图标) · 任务运行中"),
                (true, false) => w!("收起 Run 窗口  (状态栏 Run 图标)"),
                (false, true) => w!("显示 Run 窗口  (状态栏 Run 图标) · 任务运行中"),
                (false, false) => w!("显示 Run 窗口  (状态栏 Run 图标)"),
            },
        };
        let info = TTTOOLINFOW {
            // V2 size also works with the Windows common controls v5.
            cbSize: std::mem::offset_of!(TTTOOLINFOW, lpReserved) as u32,
            uFlags: TTF_SUBCLASS | TTF_IDISHWND,
            hwnd: button,
            uId: button as usize,
            lpszText: text.cast_mut(),
            ..Default::default()
        };
        unsafe {
            SendMessageW(self.0, msg, 0, &info as *const _ as isize);
        }
    }
    fn dismiss(&self) {
        if !self.0.is_null() {
            unsafe {
                SendMessageW(self.0, windows_sys::Win32::UI::Controls::TTM_POP, 0, 0);
            }
        }
    }
}
// While Run occupies Winc's terminal card, turn a status click into a
// fold followed by a reveal of the requested native panel.
pub struct TerminalButton {
    hwnd: HWND,
    tip: Tip,
    pos: Option<[i32; 4]>,
}
impl TerminalButton {
    pub fn new(owner: isize) -> Option<Self> {
        Self::create(owner, false)
    }
    pub fn git(owner: isize) -> Option<Self> {
        Self::create(owner, true)
    }
    fn create(owner: isize, git: bool) -> Option<Self> {
        let hwnd = unsafe {
            let instance = GetModuleHandleW(null());
            let class = WNDCLASSW {
                lpfnWndProc: Some(button_proc),
                hInstance: instance,
                lpszClassName: if git {
                    w!("WincPythonRunGitSwitch")
                } else {
                    w!("WincPythonRunTerminalSwitch")
                },
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return None;
            }
            let h = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                class.lpszClassName,
                if git { w!("Winc Git") } else { w!("Winc terminal") },
                WS_POPUP,
                0,
                0,
                1,
                1,
                owner as HWND,
                null_mut(),
                instance,
                null(),
            );
            if h.is_null() {
                return None;
            }
            SetWindowLongPtrW(h, GWLP_USERDATA, if git { 2 } else { 1 });
            h
        };
        Some(Self {
            hwnd,
            tip: Tip::new(hwnd),
            pos: None,
        })
    }
    pub fn sync(&mut self, owner: isize, bounds: [i32; 4], scale: f64) {
        self.place(owner, bounds, scale, 52., 79);
    }
    pub fn sync_git(&mut self, owner: isize, bounds: [i32; 4], scale: f64, slot: u8) {
        if let Some(distance) = crate::panels::git_distance(slot) {
            // Alpha zero would let the click through and open Git too early.
            self.place(owner, bounds, scale, distance, 1);
        } else {
            self.hide();
        }
    }
    fn place(&mut self, owner: isize, [x, y, w, h]: [i32; 4], scale: f64, dist: f64, alpha: u8) {
        let px = |n: f64| (n * scale).round() as i32;
        let (cx, cy) = (w - px(dist), h - px(13.));
        let (bw, bh) = (px(26.), px(20.));
        let target = [x + cx - bw / 2, y + cy - bh / 2, bw, bh];
        if self.pos == Some(target) && unsafe { IsWindowVisible(self.hwnd) != 0 } {
            return;
        }
        self.hide();
        let Some(mut bg) = Surface::sample(owner as HWND, w - px(4.), cy, 1, 1) else {
            return;
        };
        let color = bg.pixels()[0] & 0xffffff;
        let Some(mut tile) = Surface::new(bw, bh) else {
            return;
        };
        tile.pixels().fill(0xff000000 | color);
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            if UpdateLayeredWindow(
                self.hwnd,
                null_mut(),
                &POINT {
                    x: target[0],
                    y: target[1],
                },
                &SIZE { cx: bw, cy: bh },
                tile.dc,
                &POINT::default(),
                0,
                &blend,
                ULW_ALPHA,
            ) != 0
            {
                ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                self.pos = Some(target);
            }
        }
    }
    pub fn hide(&mut self) {
        if self.pos.take().is_some() {
            self.tip.dismiss();
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }
}
impl Drop for TerminalButton {
    fn drop(&mut self) {
        unsafe {
            if !self.tip.0.is_null() {
                DestroyWindow(self.tip.0);
            }
            DestroyWindow(self.hwnd);
        }
    }
}

pub struct Badge {
    tip: Tip,
    accent: [u8; 3],
    hwnd: HWND,
    slot: Option<NativeGlyph>,
    last: Option<Instant>,
    state: Option<(i32, bool, bool)>,
    pos: Option<(i32, i32)>,
}
impl Badge {
    pub fn new(owner: isize, proxy: EventLoopProxy<String>) -> Option<Self> {
        if owner == 0 {
            return None;
        }
        Self::create(owner, Some(proxy))
    }
    // The shortcut can draw the unloaded state. Its surface is transparent
    // to mouse input, so command dispatch and trust checks stay with Winc.
    pub fn preview(owner: isize) -> Option<Self> {
        Self::create(owner, None)
    }
    fn create(owner: isize, proxy: Option<EventLoopProxy<String>>) -> Option<Self> {
        let passive = proxy.is_none();
        let hwnd = unsafe {
            let instance = GetModuleHandleW(null());
            let class = WNDCLASSW {
                lpfnWndProc: Some(button_proc),
                hInstance: instance,
                lpszClassName: if passive {
                    w!("WincPythonRunPreview")
                } else {
                    w!("WincPythonRunStatus")
                },
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return None;
            }
            CreateWindowExW(
                WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW
                    | WS_EX_LAYERED
                    | if passive { WS_EX_TRANSPARENT } else { 0 },
                class.lpszClassName,
                w!("Python Run status"),
                WS_POPUP,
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
        if !hwnd.is_null()
            && let Some(proxy) = proxy
        {
            TOGGLE.with(|s| *s.borrow_mut() = Some(proxy));
        }
        if hwnd.is_null() {
            return None;
        }
        Some(Self {
            accent: DEFAULT_ACCENT,
            tip: if passive {
                Tip(null_mut())
            } else {
                Tip::new(hwnd)
            },
            hwnd,
            slot: None,
            last: None,
            state: None,
            pos: None,
        })
    }
    pub fn hide(&mut self) {
        if self.pos.take().is_some() {
            self.tip.dismiss();
            self.last = None;
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }
    pub fn align_preview(&mut self, owner: isize, starting: bool) -> bool {
        // Winc creates the editor before its first SVG mask is available.
        // Do not cache an empty strip for a full normal polling interval.
        if starting && self.pos.is_none() {
            self.last = None;
        }
        self.sync(owner, false, false);
        self.pos.is_some()
    }
    pub fn set_palette(&mut self, p: &crate::theme::Palette) {
        use windows_sys::Win32::UI::Controls::*;
        self.accent = p.accent;
        self.state = None;
        self.last = None;
        let tip = self.tip.0;
        if !tip.is_null() {
            let color = |[r, g, b]: [u8; 3]| u32::from_le_bytes([r, g, b, 0]) as usize;
            unsafe {
                SetWindowTheme(
                    tip,
                    if p.dark {
                        w!("DarkMode_Explorer")
                    } else {
                        w!("Explorer")
                    },
                    null(),
                );
                SendMessageW(tip, TTM_SETTIPBKCOLOR, color(p.popup), 0);
                SendMessageW(tip, TTM_SETTIPTEXTCOLOR, color(p.text), 0);
            }
        }
    }
    pub fn sync(&mut self, owner: isize, open: bool, running: bool) {
        let Some([x, y, w, h]) = host::host_rect(owner) else {
            self.hide();
            self.last = None;
            return;
        };
        let scale = crate::terminal::scale(owner);
        let size = (22. * scale).round() as i32;
        let state = (size, open, running);
        if self
            .last
            .is_none_or(|at| at.elapsed() >= Duration::from_millis(175))
            || (self.slot.is_some() && self.state != Some(state))
        {
            let next = locate(owner as HWND, w, h, scale);
            if self.slot != next {
                self.state = None;
            }
            self.slot = next;
            self.last = Some(Instant::now());
        }
        let Some(glyph) = self.slot.as_ref() else {
            self.hide();
            return;
        };
        let left = x + w - glyph.right - size / 2;
        let top = y + h - glyph.bottom - size / 2;
        if self.state != Some(state) {
            let Some(tile) = status_tile(glyph, open, running, self.accent) else {
                self.hide();
                return;
            };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let ok = unsafe {
                UpdateLayeredWindow(
                    self.hwnd,
                    null_mut(),
                    &POINT { x: left, y: top },
                    &SIZE { cx: size, cy: size },
                    tile.dc,
                    &POINT::default(),
                    0,
                    &blend,
                    ULW_ALPHA,
                )
            };
            if ok == 0 {
                self.hide();
                return;
            }
            self.tip.dismiss();
            self.tip.describe(
                self.hwnd,
                open,
                running,
                windows_sys::Win32::UI::Controls::TTM_UPDATETIPTEXTW,
            );
            self.state = Some(state);
        }
        if self.pos != Some((left, top)) || unsafe { IsWindowVisible(self.hwnd) == 0 } {
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    null_mut(),
                    left,
                    top,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOSIZE | SWP_SHOWWINDOW,
                );
            }
            self.pos = Some((left, top));
        }
    }
}
impl Drop for Badge {
    fn drop(&mut self) {
        unsafe {
            if !self.tip.0.is_null() {
                DestroyWindow(self.tip.0);
            }
            DestroyWindow(self.hwnd);
            TOGGLE.with(|s| s.borrow_mut().take());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{aligned_glyph, locate_pixels};

    // Binary masks keep the test independent of a Winc installation,
    // the user's theme and the location of other status bar controls.
    const PLAY: [&str; 14] = [
        "....##...........",
        "...#####.........",
        "...##..###.......",
        "...##...###......",
        "...##.....###....",
        "...##.......###..",
        "...##.........##.",
        "...##.........##.",
        "...##.......###..",
        "...##.....###....",
        "...##...###......",
        "...##..###.......",
        "...#####.........",
        "....##...........",
    ];
    const HISTORY: [&str; 14] = [
        ".................",
        ".................",
        ".##.#######......",
        ".#####...###.....",
        ".###...#...##....",
        ".#####.#....#....",
        ".......#....##...",
        "..#....##...##...",
        ".##....###..##...",
        "..#......##.##...",
        "..##.......##....",
        "...##.....###....",
        "...#########.....",
        ".....#####.......",
    ];
    #[test]
    fn legacy_text_button_keeps_its_center() {
        // Winc's 12px UI font, with the leading em used by plugin.json.
        let glyph = [
            "##.......",
            "####.....",
            "##.###...",
            "##..####.",
            "##....###",
            "##..####.",
            "##.###...",
            "####.....",
            "##.......",
        ];
        for (bg, fg) in [(0x202124, 0xa2a2a2), (0xfafafa, 0x303030)] {
            for cx in [124, 169] {
                let mut strip = vec![bg; 310 * 22];
                for (row, line) in glyph.iter().enumerate() {
                    for (col, ch) in line.bytes().enumerate() {
                        if ch == b'#' {
                            strip[(row + 6) * 310 + cx + col - 4] = fg;
                        }
                    }
                }
                assert_eq!(
                    aligned_glyph(&strip, 310, 22, 1.),
                    Some((310 - cx as i32, 13, bg, fg))
                );
                strip[10 * 310 + cx] = fg;
                assert_eq!(aligned_glyph(&strip, 310, 22, 1.), None);
            }
        }
    }
    #[test]
    fn svg_centers_between_neighboring_winc_controls() {
        // Mask from a cold Winc 0.3.601 status bar, with no Run process.
        let glyph = [
            "###.........",
            "#####.......",
            "#..###......",
            "#....###....",
            "#.....####..",
            "#.......###.",
            "#.........##",
            "#.........##",
            "#.......###.",
            "#.....####..",
            "#....###....",
            "#..###......",
            "#####.......",
            "###.........",
        ];
        for scale in [1, 2, 3] {
            let w = 240 * scale;
            let h = 22 * scale;
            let mut strip = vec![0x151719; w * h];
            for (i, row) in glyph.iter().enumerate() {
                for (j, c) in row.bytes().enumerate() {
                    if c == b'#' {
                        for y in (i + 4) * scale..(i + 5) * scale {
                            strip[y * w + (90 + j) * scale..y * w + (91 + j) * scale]
                                .fill(0xaabbcc);
                        }
                    }
                }
            }
            let (r, b, _, _) =
                aligned_glyph(&strip, w as i32, h as i32, scale as f64).expect("play");
            assert_eq!((r, b), (144 * scale as i32, 13 * scale as i32));
        }
    }
    #[test]
    fn cold_and_loaded_use_the_same_center() {
        // Actual Winc mask on the first frame, before Run is loaded.
        let rows = [
            "###...", "####..", "#..##.", "#...##", "#...##", "#..##.", "####..", "###...",
        ];
        for scale in [1, 2, 3, 4] {
            for right in [109, 141, 173, 205] {
                let w = 300 * scale;
                let h = 22 * scale;
                let mut strip = vec![0x252729; w * h];
                for (row, line) in rows.iter().enumerate() {
                    for (col, ch) in line.bytes().enumerate() {
                        if ch == b'#' {
                            let x = (300 - right - 3 + col) * scale;
                            for y in (row + 7) * scale..(row + 8) * scale {
                                strip[y * w + x..y * w + x + scale].fill(0xaaaaaa);
                            }
                        }
                    }
                }
                let (r, b, _, _) = aligned_glyph(&strip, w as i32, h as i32, scale as f64)
                    .expect("initial play icon");
                assert_eq!((r, b), ((right * scale) as i32, (13 * scale) as i32));
            }
        }
    }
    #[test]
    fn larger_startup_svg_uses_same_anchor_as_live_switch() {
        let mask = [
            "###.......",
            "#####.....",
            "##.###....",
            "##...###..",
            "##....###.",
            "##......##",
            "##......##",
            "##....###.",
            "##...###..",
            "##.###....",
            "#####.....",
            "###.......",
        ];
        for scale in [1, 2, 3, 4] {
            let mut strip = vec![0x171819; 310 * 22 * scale * scale];
            for (row, line) in mask.iter().enumerate() {
                for (col, ink) in line.bytes().enumerate() {
                    if ink == b'#' {
                        let x = (162 + col) * scale;
                        for y in (5 + row) * scale..(6 + row) * scale {
                            let pos = y * 310 * scale + x;
                            strip[pos..pos + scale].fill(0xa0a0a0);
                        }
                    }
                }
            }
            let n = scale as i32;
            let (r, b, _, _) = aligned_glyph(&strip, 310 * n, 22 * n, n as f64).unwrap();
            assert_eq!((r, b), (143 * n, 13 * n));
        }
    }
    #[test]
    fn status_play_copies_native_pixels_and_only_live_tasks_have_a_dot() {
        for size in [22, 28, 33, 44] {
            let bg = 0x18191b;
            let fg = 0xaabbcc;
            let mut pixels = vec![bg; (size * size) as usize];
            // An asymmetric, antialiased raster must remain at its exact
            // physical coordinates, even at fractional interface zoom.
            pixels[(size / 2 * size + size / 2 - 3) as usize] = fg;
            pixels[(size / 2 * size + size / 2 + 2) as usize] = 0x59626a;
            let glyph = super::NativeGlyph {
                right: 150,
                bottom: 13,
                size,
                bg,
                fg,
                pixels,
            };
            for open in [true, false] {
                let mut idle =
                    super::status_tile(&glyph, open, false, super::DEFAULT_ACCENT).unwrap();
                let mut live =
                    super::status_tile(&glyph, open, true, super::DEFAULT_ACCENT).unwrap();
                let (idle, live) = (idle.pixels(), live.pixels());
                for (index, (&a, &b)) in idle.iter().zip(live.iter()).enumerate() {
                    let (y, x) = (index as i32 / size, index as i32 % size);
                    if !open {
                        assert_eq!(a, 0xff000000 | glyph.pixels[index]);
                    }
                    if a != b {
                        assert!(x > size / 2 && y < size / 2);
                    }
                }
                assert!(live.contains(&0xff5db66e));
                assert!(!idle.contains(&0xff5db66e));
                assert_eq!(idle.contains(&0xff3574f0), open);
                let marker = (size / 2 * size + size / 2 - 3) as usize;
                assert_eq!(idle[marker], if open { 0xfffafcff } else { 0xffaabbcc });
            }
        }
    }
    #[test]
    fn history_is_never_a_run_target() {
        for (bg, fg) in [(0x202124, 0xa2a2a2), (0xfafafa, 0x303030)] {
            let mut strip = vec![bg; 310 * 22];
            let stamp = |data: &mut [u32], icon: [&str; 14], x: usize, y: usize| {
                for (row, line) in icon.iter().enumerate() {
                    for (col, ch) in line.bytes().enumerate() {
                        if ch == b'#' {
                            data[(y + row - 7) * 310 + x + col - 8] = fg;
                        }
                    }
                }
            };
            stamp(&mut strip, HISTORY, 228, 10);
            assert_eq!(locate_pixels(&strip, 310, 22, 1.), None);
            assert_eq!(aligned_glyph(&strip, 310, 22, 1.), None);
            for cx in [131, 191] {
                let mut with_run = strip.clone();
                stamp(&mut with_run, PLAY, cx, 11);
                let (right, bottom, back, stroke) =
                    locate_pixels(&with_run, 310, 22, 1.).expect("Run button");
                assert!((310 - right - cx as i32).abs() <= 1);
                assert_eq!((bottom, back, stroke), (13, bg, fg));
            }
        }
    }
}
