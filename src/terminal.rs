//! Stock Winc has no public dock API. Share only a verified bottom terminal
//! card. The host owns layout, divider gestures, shell and session lifetime.
//! Never send keystrokes or commands to a shell.
use crate::{
    badge::{Surface, TerminalButton},
    host, motion::DragTransition, panels,
};
use std::{
    cell::Cell,
    path::Path,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{HWND, POINT},
    UI::WindowsAndMessaging::{
        GUITHREADINFO, GetCursorPos, GetGUIThreadInfo, GetWindowThreadProcessId,
    },
};

// Winc starts its animation on a later paint than our posted click. Allow
// two presentation intervals before accepting the divider's final pixel.
const SETTLED: Duration = crate::motion::DURATION.saturating_add(Duration::from_millis(34));

#[derive(Clone, Copy)]
struct Options {
    bottom: bool,
    animations: bool,
    zoom: f64,
}
fn options(path: Option<&Path>) -> Options {
    let v = match path {
        Some(p) if p.is_file() => crate::theme::read(p),
        _ => Some(serde_json::Value::Null),
    };
    let Some(v) = v else {
        return Options {
            bottom: false,
            animations: true,
            zoom: 1.,
        };
    };
    let zoom = v["ui"]["zoom"]
        .as_f64()
        .filter(|z| (70.0..=200.0).contains(z))
        .unwrap_or(100.)
        .round()
        / 100.;
    Options {
        animations: v["ui"]["animations"].as_bool() != Some(false),
        bottom: v["terminal"]["enabled"].as_bool() != Some(false)
            && matches!(v["terminal"]["position"].as_str(), None | Some("bottom")),
        zoom,
    }
}
thread_local! {
    static CACHE:Cell<Option<(isize,Instant,Options)>> = const {Cell::new(None)};
}
fn current(owner: isize) -> Options {
    CACHE.with(|cache| {
        if let Some((id, at, v)) = cache.get()
            && id == owner
            && at.elapsed() < Duration::from_millis(350)
        {
            return v;
        }
        let v = options(crate::motion::config(host::pid(owner as HWND)).as_deref());
        cache.set(Some((owner, Instant::now(), v)));
        v
    })
}
pub fn enabled(owner: isize) -> bool {
    current(owner).bottom
}
pub fn scale(owner: isize) -> f64 {
    (host::scale(owner) * current(owner).zoom).clamp(0.7, 6.)
}

// Only the geometry of the requested project is used. Read once at startup,
// then prefer the last settled divider seen in this Winc window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub height: i32,
    pub maximized: bool,
}
impl Size {
    pub fn remember_open(&mut self, owner: isize, bounds: [i32; 4], scale: f64) {
        // Once Winc has folded the shell we cannot measure its divider
        // until the next reveal is over. Capture manual changes before it moves.
        if enabled(owner) {
            match measured(owner, bounds, scale) {
                Some(Layout::Maximized) => self.maximized = true,
                Some(Layout::Split(h)) => {
                    self.height = (h as f64 / scale).round().max(96.) as i32;
                    self.maximized = false;
                }
                _ => {}
            }
        }
    }
    fn opening(self, initial: Option<Layout>, scale: f64) -> Layout {
        let hint = (f64::from(self.height) * scale).round() as i32;
        match initial {
            Some(Layout::Maximized) => Layout::Maximized,
            Some(Layout::Split(h)) => Layout::Split(h.max(hint)),
            _ if self.maximized => Layout::Maximized,
            _ => Layout::Split(hint),
        }
    }
}
pub fn initial_size(root: &Path) -> Option<Size> {
    let file = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("winc/state.json");
    if root.as_os_str().is_empty() || std::fs::metadata(&file).ok()?.len() > 4 * 1024 * 1024 {
        return None;
    }
    session_size(&std::fs::read(file).ok()?, root)
}
fn session_size(bytes: &[u8], root: &Path) -> Option<Size> {
    #[derive(serde::Deserialize)]
    struct Session {
        folder: Option<std::path::PathBuf>,
        terminal: Option<Geometry>,
    }
    #[derive(serde::Deserialize)]
    struct Geometry {
        height: Option<f64>,
        maximized: Option<bool>,
    }
    #[derive(serde::Deserialize)]
    struct State {
        sessions: Vec<Session>,
    }
    let state: State = serde_json::from_slice(bytes).ok()?;
    let key = crate::settings::key(root);
    let saved = state.sessions.into_iter().find_map(|s| {
        (crate::settings::key(&s.folder?) == key).then_some(s.terminal?)
    })?;
    let height = saved.height?;
    (96.0..=2400.).contains(&height).then_some(Size {
        height: height.round() as i32,
        maximized: saved.maximized.unwrap_or(false),
    })
}

// Sample only the outermost column of the right-hand card and the frame.
// The two equal corner arcs widen the 6-unit divider by equal amounts.
// The middle of this band is 3 units ABOVE the actual top of the terminal.
fn divider(data: &[u32], width: i32, rows: i32, scale: f64) -> Option<i32> {
    if width < 3 || rows < 1 || data.len() != (width * rows) as usize {
        return None;
    }
    let px = |n: f64| (n * scale).round() as i32;
    let bg = data[(width - 1) as usize] & 0xffffff;
    let gap = |y: i32| (data[(y * width) as usize] & 0xffffff) == bg;
    let mut y = px(138.);
    let mut result = None;
    while y < rows - px(16.) {
        if !gap(y) {
            y += 1;
            continue;
        }
        let start = y;
        while y < rows && gap(y) {
            y += 1;
        }
        let span = y - start;
        if start <= px(138.) || span < px(7.) || span > px(28.) || y >= rows - px(6.) {
            continue;
        }
        let top = (start + y + px(6.) + 1) / 2;
        if top < px(157.) || top >= rows {
            continue;
        }
        if result.is_some() {
            return None;
        }
        result = Some(rows - top);
    }
    result
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    Split(i32),
    Moving(i32),
    Maximized,
}

// The native header moves next to the window controls when maximized.
// Require the arrows AND the bottom dock's downward fold glyph. Never
// assume the action is present in a narrow or differently arranged panel.
fn arrow_slot(data: &[u32], width: i32, rows: i32, scale: f64, full: bool) -> Option<i32> {
    let px = |v: f64| (v * scale).round() as i32;
    if width < px(100.) || rows < px(18.) || data.len() != (width * rows) as usize {
        return None;
    }
    let green = |x: i32, y: i32| ((data[(y * width + x) as usize] >> 8) & 255) as i32;
    let glyph = |dist: f64, marks: &[(f64, f64)], blanks: &[(f64, f64)]| {
        let cx = width - px(dist);
        let cy = rows / 2;
        let bg = green(cx - px(9.), cy);
        let ink = |&(dx, dy): &(f64, f64)| {
            let x = cx + px(dx);
            let y = cy + px(dy);
            let r = px(0.85).max(1);
            (y - r..=y + r).any(|j| {
                (x - r..=x + r).any(|i| {
                    (0..width).contains(&i)
                        && (0..rows).contains(&j)
                        && (green(i, j) - bg).abs() >= 26
                })
            })
        };
        marks.iter().all(ink) && !blanks.iter().any(ink)
    };
    // The position button between restore and fold is omitted when the
    // second dock is occupied. Winc's slot spacing is 32 logical pixels.
    if !glyph(
        16.,
        &[(-3., -3.), (3., -3.), (0., 0.), (-3., 3.), (3., 3.)],
        &[(-7., 0.), (7., 0.)],
    ) {
        return None;
    }
    let points = if full {
        [
            (1., -4.),
            (4., -2.),
            (4., -4.),
            (-2., 3.),
            (-4., 1.),
            (-5., 4.),
        ]
    } else {
        [
            (2., -5.),
            (4., -3.),
            (4., -5.),
            (-3., 4.),
            (-5., 2.),
            (-5., 4.),
        ]
    };
    let mut matches = [80., 48.]
        .into_iter()
        .filter(|&dist| glyph(dist, &points, &[(-4., -4.), (4., 4.)]));
    let slot = matches.next()?;
    matches.next().is_none().then(|| px(slot))
}

fn toolbar_button(
    owner: isize,
    [_, _, w, h]: [i32; 4],
    scale: f64,
    layout: Layout,
) -> Option<[i32; 2]> {
    let px = |v: f64| (v * scale).round() as i32;
    let (right, y) = match layout {
        Layout::Maximized => (w - px(110.), px(26.)),
        Layout::Split(height) => (w - px(12.), h - px(26.) - height + px(18.)),
        Layout::Moving(_) => return None,
    };
    let (width, rows) = (px(100.), px(18.));
    let mut toolbar = Surface::sample(owner as HWND, right - width, y - rows / 2, width, rows)?;
    let offset = arrow_slot(
        toolbar.pixels(),
        width,
        rows,
        scale,
        layout == Layout::Maximized,
    )?;
    Some([right - offset, y])
}

// Winc grows a single card over a stationary editor. Its moving top
// corner touches the frame for only one radius, with no divider gap.
// Track the live edge rather than starting a second animation clock.
fn moving_height(data: &[u32], width: i32, rows: i32, scale: f64) -> Option<i32> {
    let px = |v: f64| (v * scale).round() as i32;
    if width < 3 || rows < px(120.) || data.len() != (width * rows) as usize {
        return None;
    }
    let frame = data[width as usize - 1] & 0xffffff;
    let is_frame = |y: i32| data[(y * width) as usize] & 0xffffff == frame;
    let mut y = px(14.);
    let mut result = None;
    while y < rows - px(85.) {
        if !is_frame(y) {
            y += 1;
            continue;
        }
        let top = y;
        while y < rows && is_frame(y) {
            y += 1;
        }
        if top > px(14.) && (px(2.)..=px(8.)).contains(&(y - top)) {
            if result.is_some() {
                return None;
            }
            result = Some(rows - top);
        }
    }
    result
}

fn measured(owner: isize, [_, _, w, h]: [i32; 4], scale: f64) -> Option<Layout> {
    let px = |n: f64| (n * scale).round() as i32;
    let edge = px(6.) + 1;
    let rows = h - px(26.);
    let mut band = Surface::sample(owner as HWND, w - edge, 0, edge, rows)?;
    if let Some(height) = divider(band.pixels(), edge, rows, scale) {
        return Some(Layout::Split(height));
    }
    if toolbar_button(owner, [0, 0, w, h], scale, Layout::Maximized).is_some() {
        return Some(Layout::Maximized);
    }
    moving_height(band.pixels(), edge, rows, scale).map(Layout::Moving)
}
// Track the point grabbed on Winc's six-unit divider.
fn grab_offset(cursor: i32, top: i32, scale: f64) -> Option<i32> {
    let gap = (6. * scale).round() as i32;
    let offset = top - cursor;
    (1..=gap).contains(&offset).then_some(offset)
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DragPosition {
    split: i32,
    preview: i32,
    full: i32,
    extended: bool,
    snapped: bool,
}
fn pointer_split(cursor: i32, offset: i32, height: i32, scale: f64) -> Option<DragPosition> {
    let px = |n: f64| (n * scale).round() as i32;
    let bottom = height - px(26.);
    // Winc reserves the title, a minimum editor and the divider. During
    // the next 60 logical pixels its split no longer moves, but Run can
    // still follow the pointer until the native maximize gesture starts.
    let limit = bottom - px(46. + 120. + 6.);
    let snap = limit + px(60.);
    let wanted = bottom - (cursor + offset);
    (wanted > px(96.) && limit >= px(96.)).then_some(DragPosition {
        split: wanted.min(limit),
        preview: wanted.min(snap),
        full: bottom - px(6.),
        extended: wanted > limit,
        snapped: wanted > snap,
    })
}
// Cover the recent pointer positions while Winc presents its own divider.
// Growing is immediate. Shrinking follows by one short presentation interval
// without synchronously reading the host's GPU surface on every mouse move.
#[derive(Default)]
struct Divider {
    recent: std::collections::VecDeque<(Instant, i32)>,
    position: Option<DragPosition>,
    transition: Option<DragTransition>,
}
impl Divider {
    fn track(&mut self, now: Instant, height: i32) -> i32 {
        let delay = Duration::from_millis(11);
        while self.recent.get(1).is_some_and(|(at, _)| now.duration_since(*at) >= delay) {
            self.recent.pop_front();
        }
        self.recent.push_back((now, height));
        self.recent.iter().fold(height, |h, (_, prev)| h.max(*prev))
    }
    fn frame(&self, now: Instant) -> Option<(i32, u16)> {
        let pos = self.position?;
        let target = if pos.snapped { (pos.full, 1000) } else { (pos.preview, 0) };
        Some(self.transition.map_or(target, |t| t.frame(now, target)))
    }
    fn update(&mut self, now: Instant, mut pos: DragPosition, animate: bool) -> Layout {
        pos.preview = self.track(now, pos.preview);
        let was_snapped = self.position.is_some_and(|p| p.snapped);
        if was_snapped != pos.snapped {
            let mut from = self.frame(now).unwrap_or((pos.preview, 0));
            // A fast upward swipe can cross the whole snap range in one tick.
            if pos.snapped {
                from.0 = from.0.max(pos.preview);
            }
            self.transition = animate.then(|| DragTransition::snap(from, pos.snapped, now));
        }
        self.position = Some(pos);
        if pos.snapped { Layout::Maximized } else { Layout::Split(pos.split) }
    }
    fn release(&mut self, now: Instant, animate: bool) {
        self.recent.clear();
        let Some(mut pos) = self.position else { return };
        if !pos.snapped && pos.preview != pos.split {
            // Only the visual preview can extend above the actual split.
            // Never persist it as the terminal's restore height.
            if animate && (pos.extended || self.settling(now))
                && let Some(from) = self.frame(now)
            {
                self.transition = Some(DragTransition::settle(from, now, self.transition));
            }
            pos.preview = pos.split;
            self.position = Some(pos);
        }
    }
    fn settling(&self, now: Instant) -> bool {
        self.transition.is_some_and(|t| !t.done(now))
    }
}
fn cursor() -> Option<POINT> {
    let mut p = POINT::default();
    (unsafe { GetCursorPos(&mut p) } != 0).then_some(p)
}
// Winc uses the same status button for the terminal, outline, search results
// and its own script output. Observe only the selected tab's background at
// the very top of the native header. No labels, editor or output text.
pub(crate) fn tab_points(width: i32, header: i32, scale: f64) -> (i32, impl Iterator<Item = i32>) {
    let px = |n: f64| (n * scale).round() as i32;
    let y = header / 2 - px(11.);
    let end = (width - px(174.)).min(px(1440.));
    (y, (px(13.)..end).step_by(px(10.).max(1) as usize))
}

#[derive(Default)]
struct Tabs {
    geometry: Option<[i32; 3]>,
    last: Option<Instant>,
    selected: Option<(usize, usize)>,
    pending: Option<(usize, usize)>,
}
impl Tabs {
    fn selection(colors: &[u32]) -> Option<(usize, usize)> {
        // The background covers most samples. Accept just one continuous
        // selected capsule. Reject blank, animated and obscured frames.
        let mut bg = 0;
        let mut count = 0;
        for &c in colors {
            if count == 0 {
                bg = c;
            }
            count += if bg == c { 1 } else { -1 };
        }
        let ink = |c: &u32| {
            [0, 8, 16]
                .into_iter()
                .any(|n| (((*c >> n) & 255u32) as i32 - ((bg >> n) & 255u32) as i32).abs() >= 5)
        };
        let start = colors.iter().position(ink)?;
        let end = colors.iter().rposition(ink)? + 1;
        if !(3..=30).contains(&(end - start))
            || (end - start) * 2 >= colors.len()
            || !colors[start..end].iter().all(ink)
            || colors[start + 1..end - 1]
                .iter()
                .any(|c| *c != colors[start + 1])
        {
            return None;
        }
        Some((start, end))
    }
    fn changed(&mut self, geometry: [i32; 3], colors: &[u32]) -> bool {
        if self.geometry != Some(geometry) {
            self.geometry = Some(geometry);
            self.selected = None;
            self.pending = None;
        }
        let Some(tab) = Self::selection(colors) else {
            self.pending = None;
            return false;
        };
        if *self.selected.get_or_insert(tab) == tab {
            self.pending = None;
            return false;
        }
        self.pending.replace(tab) == Some(tab)
    }
}
pub struct Terminal {
    tabs: Tabs,
    pub layout: Layout,
    resize: Option<crate::motion::Resize>,
    reused: bool,
    pub measured: bool,
    pub dragging: bool,
    // A lost reservation may need a fresh probe after a host layout change.
    pub probing: bool,
    grab: Option<i32>,
    divider: Divider,
    began: Instant,
    hold_until: Instant,
    next: Instant,
    until: Instant,
    bounds: [i32; 4],
    lost: Option<Instant>,
    button: TerminalButton,
    git: Option<TerminalButton>,
    slot: u8,
    opening: bool,
}
pub enum State {
    Ready,
    Gone,
    Unavailable,
}
#[derive(Debug, PartialEq, Eq)]
enum LostLayout {
    Wait,
    Probe,
    Gone,
    Unavailable,
}
fn lost_layout(
    open: bool,
    captured: bool,
    measured: bool,
    age: Duration,
    lost: Duration,
) -> LostLayout {
    if !open && lost > Duration::from_millis(75) && (measured || age > Duration::from_millis(360)) {
        if measured {
            LostLayout::Gone
        } else {
            LostLayout::Unavailable
        }
    } else if open && !captured && lost > Duration::from_millis(650) {
        LostLayout::Probe
    } else {
        LostLayout::Wait
    }
}
impl Terminal {
    pub fn dock_supported(owner: isize, bounds: [i32; 4], scale: f64) -> bool {
        enabled(owner) && bounds[3] >= (300. * scale).ceil() as i32
    }
    pub fn reserve(
        owner: isize,
        pid: u32,
        hint: Size,
        bounds: [i32; 4],
        scale: f64,
        f: &panels::Icons,
    ) -> Option<Self> {
        if host::pid(owner as HWND) != pid
            || !host::winc(pid)
            || host::host_rect(owner) != Some(bounds)
            || !f.terminal
            || f.hover & 1 != 0
            || f.lit & f.present & !1 != 0
        {
            return None;
        }
        let reused = f.lit & 1 != 0;
        let button = TerminalButton::new(owner)?;
        let initial = if reused {
            measured(owner, bounds, scale).filter(|l| !matches!(l, Layout::Moving(_)))
        } else {
            None
        };
        let now = Instant::now();
        let layout = hint.opening(initial, scale);
        let mut terminal = Self {
            tabs: Tabs::default(),
            layout,
            resize: None,
            reused,
            measured: initial == Some(layout),
            dragging: false,
            probing: false,
            grab: None,
            divider: Divider::default(),
            began: now,
            hold_until: if initial == Some(layout) { now } else { now + SETTLED },
            next: now,
            until: now + Duration::from_millis(320),
            bounds,
            lost: None,
            button,
            git: TerminalButton::git(owner),
            slot: f.git,
            opening: !reused,
        };
        terminal.sync_buttons(owner, bounds, scale, f.git);
        Some(terminal)
    }
    fn sync_buttons(&mut self, owner: isize, bounds: [i32; 4], scale: f64, slot: u8) {
        self.button.sync(owner, bounds, scale);
        self.slot = slot;
        if let Some(git) = &mut self.git {
            git.sync_git(owner, bounds, scale, slot);
        }
    }
    fn hide_buttons(&mut self) {
        self.button.hide();
        if let Some(git) = &mut self.git {
            git.hide();
        }
    }
    // Called after Run has begun presenting its own reveal.
    pub fn open(&mut self, owner: isize, pid: u32) -> bool {
        if !self.opening || self.bounds == [0; 4] {
            return true;
        }
        let wait = self.began.elapsed() < SETTLED;
        let Some((scale, flags)) = panels::sample(owner, self.bounds) else {
            return wait;
        };
        if !flags.terminal || flags.hover & 1 != 0 || flags.lit & flags.present & !1 != 0 {
            return wait;
        }
        if flags.lit & 1 != 0 {
            // An earlier native click can paint after Run reserved the slot.
            // The active card is already available and its session stays open.
            self.reused = true;
        } else if !panels::toggle_button(owner, pid, self.bounds, scale, 1, false) {
            // A fast click can leave Winc processing capture or repaint.
            // The next attempt verifies the same control and its state.
            return wait;
        }
        self.opening = false;
        self.began = Instant::now();
        self.hold_until = self.began + SETTLED;
        true
    }
    pub fn release(mut self, owner: isize, pid: u32) {
        // Shutdown and layout fallback return a pre-existing card to Winc.
        // Explicit panel actions, including detach, go through Fold instead.
        if self.reused {
            return;
        }
        self.hide_buttons();
        if let Some(bounds) = host::host_rect(owner)
            && let Some((s, f)) = panels::sample(owner, bounds)
            && f.terminal
            && f.lit & !f.hover & 1 != 0
        {
            panels::toggle_button(owner, pid, bounds, s, 1, true);
        }
    }
    pub fn fast(&self) -> bool {
        Instant::now() < self.until
    }
    pub fn moving(&self) -> bool {
        self.dragging || self.resize.is_some() || self.divider.position.is_some()
    }
    pub fn drag_split(&self) -> Option<i32> {
        self.divider.position.map(|pos| pos.split)
    }
    pub fn resize_frame(&self) -> Option<(i32, u16)> {
        let now = Instant::now();
        self.resize.map(|r| r.frame(now)).or_else(|| self.divider.frame(now))
    }
    pub fn tab_changed(&mut self, owner: isize, viewport: HWND, inset: i32, header: i32) -> bool {
        // Until maximize/restore finishes, the target row can still contain
        // a selected editor tab. Never use it as a terminal tab baseline.
        if self.resize.is_some()
            || Instant::now() < self.hold_until
            || self.lost.is_some()
            || (!self.reused
                && self.began.elapsed() < crate::motion::DURATION + Duration::from_millis(60))
            || self.probing
            || self.dragging
            || header <= 0
            || !self.measured
            || matches!(self.layout, Layout::Moving(_))
        {
            self.tabs.pending = None;
            return false;
        }
        let period = if self.tabs.pending.is_some() { 20 } else { 65 };
        if self
            .tabs
            .last
            .is_some_and(|t| t.elapsed() < Duration::from_millis(period))
        {
            return false;
        }
        self.tabs.last = Some(Instant::now());
        let Some([x, y, width, _]) = host::rect(viewport) else {
            return false;
        };
        let Some([left, top, w, h]) = host::host_rect(owner) else {
            return false;
        };
        let s = scale(owner);
        let (dy, xs) = tab_points(width, header, s);
        let row = y - top + inset + dy;
        let start = x - left;
        if start < 0 || row < 0 || row >= h || start + width > w {
            return false;
        }
        let mut colors = [0u32; 160];
        let Some(mut band) = Surface::sample(owner as HWND, start, row, width, 1) else {
            return false;
        };
        let data = band.pixels();
        let mut n = 0;
        for i in xs.take(colors.len()) {
            colors[n] = data[i as usize] & 0xffffff;
            n += 1;
        }
        self.tabs
            .changed([width, header, (s * 1000.).round() as i32], &colors[..n])
    }
    pub fn toggle_maximized(&mut self, owner: isize, pid: u32, split: i32, animate: bool) -> bool {
        if self.resize.is_some() {
            return true;
        }
        if !self.measured || !enabled(owner) || self.lost.is_some() || self.moving() {
            return false;
        }
        let growing = matches!(self.layout, Layout::Split(_));
        let s = scale(owner);
        let full = self.bounds[3] - (26. * s).round() as i32 - (6. * s).round() as i32;
        if full <= 0 || matches!(self.layout, Layout::Moving(_)) {
            return false;
        }
        let split = match self.layout {
            Layout::Split(h) => h,
            _ => (split as f64 * s).round() as i32,
        };
        // When growing, show the first Run frames before posting the host
        // click. A restore starts underneath the still maximized Run panel.
        if (!animate || !growing) && !self.press_maximized(owner, pid) {
            return false;
        }
        self.resize =
            animate.then(|| crate::motion::Resize::new(split, full, growing, Instant::now()));
        true
    }
    fn press_maximized(&mut self, owner: isize, pid: u32) -> bool {
        let bounds = self.bounds;
        let sent = panels::press_verified(owner, pid, bounds, || {
            let (scale, f) = panels::sample(owner, bounds)?;
            if !f.terminal
                || f.lit & !f.hover & 1 == 0
                || f.lit & f.present & !1 != 0
                || measured(owner, bounds, scale)? != self.layout
            {
                return None;
            }
            toolbar_button(owner, bounds, scale, self.layout)
        });
        if sent {
            // The intermediate frames are for presentation only. Reacquire
            // the actual layout once the host's divider is stationary.
            self.layout = Layout::Maximized;
            self.tabs = Tabs::default();
            self.hold_until = Instant::now() + SETTLED;
            self.next = self.hold_until;
            self.until = self.next + Duration::from_millis(100);
        }
        sent
    }
    pub fn capture_start(&mut self, owner: isize, viewport: HWND, inset: i32) {
        self.grab = None;
        if self.measured
            && matches!(self.layout, Layout::Split(_))
            && let Some([left, top, width, _]) = host::rect(viewport)
            && let Some(p) = cursor()
            && (left..left + width).contains(&p.x)
        {
            self.grab = grab_offset(p.y, top + inset, scale(owner));
            if self.grab.is_some() {
                self.divider = Divider::default();
            }
        }
    }
    pub fn suspend(&mut self) {
        self.resize = None;
        self.divider = Divider::default();
        self.tabs = Tabs::default();
        // Minimizing Winc moves its entire child tree offscreen. Keep the
        // viewport and its clip intact for the very first restored frame.
        // Only a confirmed loss of geometry (LostLayout::Probe) should
        // hide Run and let the underlying terminal paint on its own.
        self.grab = None;
        self.dragging = false;
        self.bounds = [0; 4];
        self.hide_buttons();
        self.lost = None;
        self.next = Instant::now();
    }
    pub fn follow(&mut self, owner: isize, pid: u32, bounds: [i32; 4]) -> State {
        if self.bounds == [0; 4] {
            let now = Instant::now();
            self.bounds = bounds;
            self.until = now + SETTLED;
            // During restore Winc may present a cleared or stretched frame.
            // Keep the last stable divider while the host repaints.
            self.hold_until = self.hold_until.max(now + Duration::from_millis(90));
            self.sync_buttons(owner, bounds, scale(owner), self.slot);
        }
        if self.opening {
            return State::Ready;
        }
        let now = Instant::now();
        if let Some(resize) = self.resize {
            if self.bounds != bounds {
                self.resize = None;
            } else if matches!(self.layout, Layout::Split(_)) {
                if !resize.can_expand_host(now) || self.press_maximized(owner, pid) {
                    return State::Ready;
                }
                // A changed host or a new mouse capture cancelled the click.
                self.resize = None;
            } else if now < self.hold_until {
                return State::Ready;
            } else {
                self.resize = None;
            }
        }
        // Winc captures the pointer during native divider drags. An idle
        // console doesn't need to copy the frame edge 120 times a second.
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let captured = unsafe {
            let thread = GetWindowThreadProcessId(owner as HWND, std::ptr::null_mut());
            thread != 0
                && GetGUIThreadInfo(thread, &mut info) != 0
                && info.hwndCapture == owner as HWND
        };
        let released = self.dragging && !captured;
        if self.bounds != bounds {
            self.divider = Divider::default();
        } else if released {
            self.divider.release(now, current(owner).animations);
        }
        if !captured || self.bounds != bounds {
            self.dragging = false;
            self.grab = None;
        }
        if self.bounds != bounds || released {
            self.bounds = bounds;
            self.until = now + Duration::from_millis(230);
            self.next = now;
        }
        if !self.dragging && self.divider.position.is_some() {
            // The native snap continues after mouse-up. Re-measure once
            // it has finished instead of sampling every intermediate frame.
            if self.divider.settling(now) {
                return State::Ready;
            }
            self.divider = Divider::default();
            self.next = now;
        }
        if !captured && now < self.next {
            return State::Ready;
        }
        // The divider moves every frame during a reveal. Following the last
        // sampled frame exposes the next frame of the native shell above Run.
        if now < self.hold_until {
            self.next = self.hold_until;
            return State::Ready;
        }
        // Winc captures clicks on the whole editor. Only a changing edge
        // confirms a divider drag. After confirmation, use the captured
        // pointer when available, with edge tracking as the fallback.
        if captured && self.measured {
            if now < self.next && self.dragging {
                return State::Ready;
            }
            self.until = now + Duration::from_millis(160);
            self.next = now + Duration::from_millis(4);
            let s = scale(owner);
            let direct = self
                .grab
                .and_then(|dy| pointer_split(cursor()?.y - bounds[1], dy, bounds[3], s));
            let next = match direct {
                Some(pos) => {
                    if !self.dragging && self.layout == Layout::Split(pos.preview) {
                        return State::Ready;
                    }
                    self.dragging = true;
                    Some(self.divider.update(now, pos, current(owner).animations))
                }
                None => {
                    self.divider = Divider::default();
                    measured(owner, bounds, s)
                }
            };
            if let Some(layout) = next {
                self.dragging |= layout != self.layout;
                // Capture notifications may arrive after the pointer left
                // the six-pixel divider. Reacquire only on a measured edge.
                if self.dragging && self.grab.is_none()
                    && let Layout::Split(height) = layout
                    && let Some(p) = cursor()
                {
                    let top = bounds[1] + bounds[3] - (26. * s).round() as i32 - height;
                    self.grab = grab_offset(p.y, top, s).or_else(|| {
                        // A fast first move can outrun the capture notification.
                        // A changed native split confirms which grip is held.
                        let gap = (6. * s).round() as i32;
                        ((bounds[0]..bounds[0] + bounds[2]).contains(&p.x)
                            && (p.y - top).abs() <= (64. * s).round() as i32)
                            .then_some((gap / 2).max(1))
                    });
                }
                self.layout = layout;
                self.lost = None;
                if !matches!(layout, Layout::Moving(_)) {
                    self.probing = false;
                }
            }
            return State::Ready;
        }
        self.next = now + Duration::from_millis(if self.fast() { 8 } else { 45 });
        if !enabled(owner) {
            return State::Gone;
        }
        // Unobservable (busy repaint, settings hover, minimize) is not closed.
        let Some((s, f)) = panels::sample(owner, bounds) else {
            return State::Ready;
        };
        let open = f.terminal && f.lit & 1 != 0;
        if open {
            if let Some(layout) = measured(owner, bounds, s) {
                if self.layout != layout {
                    self.until = now + Duration::from_millis(210);
                    self.next = now + Duration::from_millis(8);
                }
                if matches!(layout, Layout::Moving(_)) {
                    // A lone arc is transient evidence only. It cannot
                    // establish or extend ownership of a terminal.
                    if self.measured {
                        self.layout = layout;
                    }
                } else {
                    self.measured = true;
                    self.layout = layout;
                    self.lost = None;
                    self.probing = false;
                    self.sync_buttons(owner, bounds, s, f.git & !f.lit);
                    return State::Ready;
                }
            }
            if !self.probing {
                self.sync_buttons(owner, bounds, s, f.git & !f.lit);
            }
        } else {
            self.hide_buttons();
        }
        self.until = now + Duration::from_millis(125);
        let lost = now.saturating_duration_since(*self.lost.get_or_insert(now));
        match lost_layout(open, captured, self.measured, self.began.elapsed(), lost) {
            LostLayout::Gone => return State::Gone,
            LostLayout::Unavailable => return State::Unavailable,
            LostLayout::Probe => {
                // Keep the reservation and let Winc repaint without our child.
                self.probing = true;
                self.hide_buttons();
            }
            LostLayout::Wait => {}
        }
        State::Ready
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Destination {
    Hidden,
    Run,
    Git,
    Shell,
    Detach,
}

// Keep the reservation and its hit targets through the slide. A new click
// replaces the destination, without toggling the same host control twice.
pub struct Fold {
    terminal: Terminal,
    pub target: Destination,
    start: Instant,
    sent: bool,
    dimmed: Option<Instant>,
    settle: Duration,
}
impl Fold {
    pub fn layout(&self) -> Layout {
        self.terminal.layout
    }
    pub fn can_slide(&self) -> bool {
        self.terminal.opening || self.dimmed.is_some()
    }
    pub fn resume(self) -> Option<Terminal> {
        (!self.sent && self.dimmed.is_none()).then_some(self.terminal)
    }
    pub fn new(terminal: Terminal, target: Destination, animate: bool) -> Self {
        Self {
            terminal,
            target,
            start: Instant::now(),
            sent: false,
            dimmed: None,
            settle: if animate { crate::motion::DURATION } else { Duration::ZERO },
        }
    }
    pub fn poll(&mut self, owner: isize, pid: u32) -> Option<Destination> {
        let bounds = self.terminal.bounds;
        let age = self.start.elapsed();
        if host::host_rect(owner) != Some(bounds) || age > Duration::from_millis(750) {
            return Some(Destination::Hidden);
        }
        let (s, f) = panels::sample(owner, bounds)?;
        if !f.terminal || f.lit & f.present & !1 != 0 {
            return Some(Destination::Hidden);
        }
        if f.hover & 1 != 0 {
            return None;
        }
        if self.target == Destination::Run
            && !self.sent
            && self.dimmed.is_none()
            && (self.terminal.opening || f.lit & 1 != 0)
        {
            return Some(Destination::Run);
        }
        // The shell lives behind Run. Fold the host first, including for
        // a switch to that same shell, so it never shows through the slide.
        if f.lit & 1 != 0 {
            if self.dimmed.is_some() {
                return Some(Destination::Hidden);
            }
            if !self.sent {
                self.sent = panels::toggle_button(owner, pid, bounds, s, 1, true);
            }
            return None;
        }
        // An opening toggle can still be in Winc's queue on a double click.
        if !self.sent && !self.terminal.opening && age < Duration::from_millis(100) {
            return None;
        }
        let quiet = self.dimmed.get_or_insert_with(Instant::now).elapsed();
        if quiet < self.settle {
            return None;
        }
        match self.target {
            Destination::Git => {
                if !panels::open_git(owner, pid, bounds, self.terminal.slot) {
                    return Some(Destination::Hidden);
                }
            }
            Destination::Shell => {
                if !panels::toggle_button(owner, pid, bounds, s, 1, false) {
                    return Some(Destination::Hidden);
                }
            }
            _ => {}
        }
        Some(self.target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_use_a_valid_height_for_the_matching_project() {
        let bytes = br#"{"sessions":[{"folder":"D:/other","terminal":{"height":310}},
                      {"folder":"D:/work/","terminal":{"height":432.0,"maximized":true}},
                      {"folder":"D:/bad","terminal":{"height":12000}}]}"#;
        let size = session_size(bytes, Path::new(r"d:\WORK")).unwrap();
        assert_eq!(size.height, 432);
        assert_eq!(size.opening(None, 1.), Layout::Maximized);
        assert_eq!(size.opening(Some(Layout::Split(480)), 1.), Layout::Split(480));
        let split = Size { height: 432, maximized: false };
        assert_eq!(split.opening(Some(Layout::Split(16)), 1.25), Layout::Split(540));
        assert_eq!(split.opening(Some(Layout::Maximized), 1.), Layout::Maximized);
        for root in ["D:/bad", "D:/missing"] {
            assert_eq!(session_size(bytes, Path::new(root)), None);
        }
        assert_eq!(session_size(b"{", Path::new("D:/work")), None);
    }
    #[test]
    fn auxiliary_tab_switch_requires_a_stable_new_selection() {
        let geometry = [970, 36, 1000];
        let strip = |range: std::ops::Range<usize>, bg, tab| {
            let mut colors = vec![bg; 80];
            colors[range].fill(tab);
            colors
        };
        let shell = strip(7..14, 0x1b1e23, 0x233149);
        let outline = strip(0..6, 0x1b1e23, 0x233149);
        let search = strip(7..13, 0x1b1e23, 0x233149);
        let script = strip(15..25, 0xffffff, 0xebf1fe);
        for target in [outline, search, script] {
            let mut tabs = Tabs::default();
            assert!(!tabs.changed(geometry, &shell));
            assert!(!tabs.changed(geometry, &strip(7..14, 0xffffff, 0xebf1fe)));
            assert!(!tabs.changed(geometry, &target));
            assert!(!tabs.changed(geometry, &[0; 80]));
            assert!(!tabs.changed(geometry, &target));
            assert!(tabs.changed(geometry, &target));
            assert!(!tabs.changed([800, 40, 1000], &target));
            assert!(!tabs.changed([800, 40, 1000], &target));
        }
        let mut ambiguous = shell;
        ambiguous[20..26].fill(0x233149);
        assert_eq!(Tabs::selection(&ambiguous), None);
    }
    #[test]
    fn native_tab_samples_avoid_text_and_controls() {
        for s in [0.7, 0.9, 1., 1.25, 1.5, 2., 3., 6.] {
            for h in [36., 40.] {
                let width = (970. * s) as i32;
                let header = (h * s) as i32;
                let (y, xs) = tab_points(width, header, s);
                assert!(y > 0 && y < header / 2);
                assert!(
                    xs.into_iter()
                        .all(|x| x > 0 && x < width - (170. * s) as i32)
                );
            }
        }
    }
    #[test]
    fn an_open_terminal_never_falls_back_to_an_overlapping_panel() {
        let ms = Duration::from_millis;
        for measured in [false, true] {
            assert_eq!(
                lost_layout(true, false, measured, ms(1000), ms(649)),
                LostLayout::Wait
            );
            assert_eq!(
                lost_layout(true, false, measured, ms(1000), ms(651)),
                LostLayout::Probe
            );
            assert_eq!(
                lost_layout(true, true, measured, ms(1000), ms(1000)),
                LostLayout::Wait
            );
        }
        assert_eq!(
            lost_layout(false, false, true, ms(1000), ms(100)),
            LostLayout::Gone
        );
        assert_eq!(
            lost_layout(false, false, false, ms(1000), ms(100)),
            LostLayout::Unavailable
        );
    }
    #[test]
    fn divider_covers_a_lagging_host_only_when_shrinking() {
        let mut divider = Divider::default();
        let start = Instant::now();
        let mut sample = |ms, height| divider.track(start + Duration::from_millis(ms), height);
        assert_eq!(sample(0, 440), 440);
        assert_eq!(sample(6, 480), 480);
        assert_eq!(sample(12, 458), 480);
        assert_eq!(sample(18, 444), 480);
        assert_eq!(sample(24, 440), 458);
        assert_eq!(sample(30, 495), 495);
        assert_eq!(sample(36, 480), 495);
        assert_eq!(sample(48, 480), 480);
    }
    #[test]
    fn track_only_the_grabbed_divider_and_leave_snap_limits_to_winc() {
        for scale in [0.75, 1., 1.25, 1.5, 2.] {
            let px = |v: f64| (v * scale).round() as i32;
            let (top, height) = (px(350.), px(810.));
            assert_eq!(grab_offset(top + 10, top, scale), None);
            assert_eq!(grab_offset(top - px(6.) - 1, top, scale), None);
            for off in 1..=px(6.) {
                let y = top - off;
                assert_eq!(grab_offset(y, top, scale), Some(off));
                for dy in [-43, 0, 47] {
                    assert_eq!(
                        pointer_split(y + dy, off, height, scale).map(|p| p.split),
                        Some(height - px(26.) - top - dy)
                    );
                }
                let snap = px(172.) - px(60.);
                let at = |y| pointer_split(y - off, off, height, scale).unwrap();
                let p = at(px(160.));
                assert_eq!(p.split, height - px(26.) - px(172.));
                assert_eq!(p.preview, height - px(26.) - px(160.));
                assert!(p.extended && !p.snapped);
                assert!(!at(snap).snapped);
                assert!(at(snap - 1).snapped);
                assert_eq!(
                    pointer_split(height - px(100.) - off, off, height, scale),
                    None
                );
            }
        }
    }
    #[test]
    fn preview_follows_every_pixel_above_the_native_limit_and_settles_on_release() {
        let mut d = Divider::default();
        let mut now = Instant::now();
        let pos = |y| pointer_split(y - 3, 3, 1040, 1.).unwrap();
        for y in (112..=172).rev() {
            now += Duration::from_millis(7);
            assert_eq!(d.update(now, pos(y), true), Layout::Split(842));
            assert_eq!(d.frame(now), Some((1014 - y, 0)));
        }
        d.release(now, true);
        assert_eq!(d.frame(now), Some((902, 0)));
        assert!(d.settling(now));
        now += Duration::from_millis(120);
        assert_eq!(d.frame(now), Some((842, 0)));
        assert!(!d.settling(now));
        d.update(now, pos(240), true);
        d.update(now, pos(250), true);
        d.release(now, true);
        assert!(!d.settling(now));
        assert_eq!(d.frame(now), Some((764, 0)));
    }
    #[test]
    fn releasing_during_a_restore_does_not_jump_to_the_native_divider() {
        let mut d = Divider::default();
        let pos = |y| pointer_split(y - 3, 3, 1040, 1.).unwrap();
        let start = Instant::now();
        d.update(start, pos(80), true);
        let reverse = start + crate::motion::DURATION;
        d.update(reverse, pos(134), true);
        let release = reverse + Duration::from_millis(100);
        d.update(release, pos(134), true);
        let before = d.frame(release);
        d.release(release, true);
        assert_eq!(d.frame(release), before);
        assert_eq!(d.frame(release + crate::motion::DURATION), Some((842, 0)));
    }
    #[test]
    fn manual_snap_is_continuous_on_reversal_and_respects_the_animation_setting() {
        let mut d = Divider::default();
        let pos = |y| pointer_split(y - 3, 3, 1040, 1.).unwrap();
        let now = Instant::now();
        d.update(now, pos(112), true);
        assert_eq!(d.update(now, pos(111), true), Layout::Maximized);
        assert_eq!(d.frame(now), Some((902, 0)));
        let mid = now + Duration::from_millis(60);
        let frame = d.frame(mid).unwrap();
        assert!((903..1008).contains(&frame.0) && (1..1000).contains(&frame.1));
        assert_eq!(d.update(mid, pos(119), true), Layout::Split(842));
        assert_eq!(d.frame(mid), Some(frame));
        let later = mid + Duration::from_millis(240);
        d.update(later - Duration::from_millis(14), pos(135), true);
        d.update(later, pos(135), true);
        assert_eq!(d.frame(later), Some((879, 0)));
        d.update(later, pos(80), false);
        assert_eq!(d.frame(later), Some((1008, 1000)));
        d.update(later, pos(125), false);
        d.release(later, false);
        assert!(!d.settling(later));
        assert_eq!(d.frame(later), Some((842, 0)));
    }
    #[test]
    fn expand_requires_one_unambiguous_slot_and_a_bottom_fold() {
        for scale in [0.9, 1., 1.25, 1.5, 2.] {
            let px = |v: f64| (v * scale).round() as i32;
            let (w, h) = (px(100.), px(18.));
            let mut pixels = vec![0x1e1f22; (w * h) as usize];
            let at =
                |slot: f64, x: f64, y: f64| ((h / 2 + px(y)) * w + w - px(slot) + px(x)) as usize;
            let find = |pixels: &[u32]| arrow_slot(pixels, w, h, scale, false);
            let arrows = |pixels: &mut [u32], slot: f64| {
                for i in 4..=20 {
                    let d = f64::from(i) / 4.;
                    for (x, y) in [(d, -d), (5., -d), (d, -5.), (-d, d), (-5., d), (-d, 5.)] {
                        pixels[at(slot, x, y)] = 0xaeb4be;
                    }
                }
            };
            arrows(&mut pixels, 80.);
            assert_eq!(find(&pixels), None);
            for i in -4..=4 {
                let x = f64::from(i);
                pixels[at(16., x, -x.abs())] = 0xaeb4be;
                pixels[at(16., x, 3.)] = 0xaeb4be;
            }
            assert_eq!(find(&pixels), Some(px(80.)));
            arrows(&mut pixels, 48.);
            assert_eq!(find(&pixels), None);
        }
    }
    #[test]
    fn animation_tracks_only_one_moving_corner() {
        let mut edge = vec![0x1f2023; 7 * 684];
        for row in edge.as_chunks_mut::<7>().0 {
            row[1..].fill(0x121212);
        }
        let detect = |p: &[u32]| moving_height(p, 7, 684, 1.);
        assert_eq!(detect(&edge), None);
        for y in 29..35 {
            edge[7 * y] = 0x121212;
        }
        assert_eq!(detect(&edge), Some(655));
        for y in 311..317 {
            edge[7 * y] = 0x121212;
        }
        assert_eq!(detect(&edge), None);
        edge.fill(0);
        assert_eq!(detect(&edge), None);
    }
    #[test]
    fn missing_divider_requires_both_native_maximized_controls() {
        for scale in [0.75, 1., 1.25, 1.5, 2.] {
            let px = |x: f64| (x * scale).round() as i32;
            let (w, h) = (px(100.), px(18.));
            for (base, ink) in [(0x15171c, 0xabb2bc), (0xfafafa, 0x676767)] {
                let mut data = vec![base; (w * h) as usize];
                let matches = |data: &[u32]| arrow_slot(data, w, h, scale, true).is_some();
                let dot = |offset: f64, x: f64, y: f64| {
                    ((h / 2 + px(y)) * w + w - px(offset) + px(x)) as usize
                };
                assert!(!matches(&data));
                for i in -4..=4 {
                    let x = f64::from(i);
                    data[dot(16., x, 3.)] = ink;
                    data[dot(16., x, -x.abs())] = ink;
                }
                assert!(!matches(&data));
                for dist in [48., 80.] {
                    let mut both = data.clone();
                    // Draw continuous strokes even at fractional scale.
                    for i in 4..=20 {
                        let d = f64::from(i) / 4.;
                        for (x, y) in [(d, -d), (1., -d), (d, -2.), (-d, d), (-2., d), (-d, 1.)] {
                            both[dot(dist, x, y)] = ink;
                        }
                    }
                    assert!(matches(&both), "scale {scale}, restore slot {dist}");
                    both[dot(dist, 4., 4.)] = ink;
                    assert!(!matches(&both));
                }
            }
        }
    }
    #[test]
    fn divider_accounts_for_corners_and_gap_at_different_scales() {
        for s in [0.75, 1., 1.25, 1.5, 2.] {
            let px = |x: f64| (x * s).round() as i32;
            let width = px(6.) + 1;
            let rows = px(684.);
            for h in [96., 242., 400.] {
                let mut data = vec![0x1e1f22; (width * rows) as usize];
                for (y, row) in data.chunks_mut(width as usize).enumerate() {
                    row[1..].fill(0x15171c);
                    if (rows - px(h) - px(6.) - px(6.)..rows - px(h) + px(6.)).contains(&(y as i32))
                    {
                        row[0] = 0x15171c;
                    }
                }
                assert_eq!(divider(&data, width, rows, s), Some(px(h)));
                for i in px(203.)..px(218.) {
                    data[(i * width) as usize] = 0x15171c;
                }
                assert_eq!(divider(&data, width, rows, s), None);
                data.fill(0);
                assert_eq!(divider(&data, width, rows, s), None);
            }
        }
    }
    #[test]
    fn bottom_only_respects_jsonc_and_zoom() {
        let p = std::env::temp_dir().join(format!("run-bottom-{}.json", std::process::id()));
        for (input, bottom) in [
            (r#"{"terminal":{"enabled":false}}"#, false),
            (r#"{"terminal":{"position":"right"}}"#, false),
            (
                r#"{/* user */"terminal":{"position":"bottom"},"ui":{"zoom":125}}"#,
                true,
            ),
            ("{", false),
        ] {
            std::fs::write(&p, input).unwrap();
            let v = options(Some(&p));
            assert_eq!(v.bottom, bottom);
            if bottom {
                assert_eq!(v.zoom, 1.25);
            }
        }
        std::fs::remove_file(p).unwrap();
    }
}
