//! Stock Winc draws the bottom tools in its client surface. Watch only the
//! small status icon strip, and yield once per transition into an open panel.
//! No global hooks or reads of document/terminal content. Only on a user's
//! request to open Run, fold visible tools before reserving the bottom card.
use crate::{
    badge::Surface,
    host,
    terminal::{Destination, Size, Terminal},
};
use std::time::{Duration, Instant};
use windows_sys::Win32::{
    Foundation::{HWND, POINT},
    UI::WindowsAndMessaging::*,
};

const TIMEOUT: Duration = Duration::from_millis(950);
const STATUS_WAIT: Duration = crate::motion::DURATION.saturating_add(Duration::from_millis(50));
const SLOTS: [(u8, f64); 3] = [(1, 52.), (2, 83.), (4, 115.)];

#[derive(Default)]
pub struct Panels {
    last: Option<Instant>,
    previous: Option<u8>,
    pending: u8,
    pressed: u8,
    hovering: bool,
}

#[derive(Default)]
pub(crate) struct Icons {
    pub terminal: bool,
    // A clock can move left when Winc adds a second terminal.
    pub git: u8,
    pub present: u8,
    pub lit: u8,
    pub hover: u8,
}

fn icons(data: &[u32], w: i32, h: i32, scale: f64, cursor: Option<(f64, f64)>) -> Option<Icons> {
    let px = |n: f64| (scale * n).round() as i32;
    if w < px(127.) || h < px(20.) || data.len() != (w * h) as usize {
        return None;
    }
    let at = |x: i32, y: i32| {
        ((data[(x.clamp(0, w - 1) + y.clamp(0, h - 1) * w) as usize] >> 8) & 255) as i32
    };
    let bg = at(w - px(4.), h / 2);
    let peak = |cx: i32| {
        let mut top = [0; 3];
        for y in h / 2 - px(7.)..=h / 2 + px(7.) {
            for x in cx - px(8.)..=cx + px(8.) {
                // Ignore a terminal's unread/error dot in the upper right.
                if x > cx + px(4.) && y < h / 2 - px(3.) {
                    continue;
                }
                let d = (at(x, y) - bg).abs();
                if d > top[0] {
                    top[0] = d;
                    top.sort_unstable()
                }
            }
        }
        top[0]
    };
    // The settings gear to the right always uses Winc's inactive text.
    let muted = peak(w - px(21.));
    if muted < 32 || cursor.is_some_and(|(x, y)| (x - 21.).abs() <= 13. && (y - 13.).abs() <= 10.) {
        return None;
    }
    let mut out = Icons::default();
    let mut secondary = false;
    for (slot, dist) in SLOTS {
        if slot == 4 && !secondary {
            break;
        }
        let cx = w - px(dist);
        let field = |dx: f64, dy: f64| {
            let x = cx + px(dx);
            let y = h / 2 + px(dy);
            let radius = (scale * 0.8).round() as i32;
            (y - radius..=y + radius)
                .any(|j| (x - radius..=x + radius).any(|i| (at(i, j) - bg).abs() > muted / 3))
        };
        // Terminal frame or Git clock. A remote server glyph has two
        // separated chassis, the bell has no clock hand through its center.
        let frame = [-7., 7.]
            .iter()
            .all(|&x| [-3., 0., 3.].iter().all(|&y| field(x, y)))
            && field(0., -6.)
            && field(0., 6.)
            && (at(cx, h / 2) - bg).abs() < muted / 3;
        let clock = field(0., -2.)
            && field(0., 0.)
            && field(-5., -4.)
            && field(0., -6.)
            && field(0., 6.)
            && field(6., 0.)
            && (at(cx + px(3.), h / 2 - px(1.)) - bg).abs() < muted / 3;
        if !(clock || frame && slot != 4) {
            continue;
        }
        if slot == 1 {
            // A rectangular outline alone can also be a secondary dock.
            // Require the terminal's >_ and the empty upper right corner.
            out.terminal = frame
                && field(-3., 0.)
                && field(-4., -2.)
                && field(-4., 2.)
                && field(2., 2.25)
                // Keep the empty patch off the antialiased frame at 90%.
                && !field(3., -2.5);
        }
        if slot == 2 {
            secondary = frame
        }
        if slot != 1 && clock && !frame {
            out.git = slot;
        }
        out.present |= slot;
        if peak(cx) >= muted + 20 {
            out.lit |= slot;
        }
        if cursor.is_some_and(|(x, y)| (x - dist).abs() <= 13. && (y - 13.).abs() <= 10.) {
            out.hover |= slot;
        }
    }
    Some(out)
}

impl Panels {
    // A second Run click can reach us before the two-sample watcher has
    // observed a native open. In that case the user is switching back.
    pub fn other_active(owner: isize) -> bool {
        host::host_rect(owner)
            .and_then(|bounds| sample(owner, bounds))
            .is_some_and(|(_, f)| f.lit & f.present & !f.hover & !1 != 0)
    }
    pub fn capture_started(&mut self) {
        // Don't wait for the next idle sample on a short press.
        self.last = None;
    }
    pub fn reset(&mut self) {
        // Native panels were folded before reveal. Catch another user
        // click even when it arrives before the first visible Run frame.
        *self = Self {
            previous: Some(0),
            ..Self::default()
        };
    }
    // After a layout probe times out, the terminal we just observed is
    // not a new user action. Still react to future closes and reopens.
    pub fn terminal_already_open(&mut self) {
        *self.previous.get_or_insert(0) |= 1;
        self.pending &= !1;
        self.pressed &= !1;
    }
    fn changed(&mut self, sample: Icons, capture: bool) -> bool {
        let Icons {
            present,
            lit,
            hover,
            ..
        } = sample;
        let Some(old) = self.previous else {
            self.previous = Some(lit & !hover);
            return false;
        };
        if capture {
            self.pressed = hover & present & !old;
        } else if self.pressed != 0 {
            let click = self.pressed & hover & present;
            self.pressed = 0;
            if click != 0 {
                return true;
            }
        }
        // Hover and open have the same ink. Hold the last known state under
        // the pointer, and require two stable samples for keyboard/menu opens.
        let now = (old & (!present | hover)) | (lit & !hover);
        let rising = now & !old & present & !hover;
        let yes = rising & self.pending != 0;
        self.pending = rising;
        self.previous = Some(now & !rising);
        yes
    }
    pub fn opened(&mut self, owner: isize, bounds: [i32; 4], shared: bool) -> bool {
        let delay = if self.hovering { 10 } else { 48 };
        if self
            .last
            .is_some_and(|t| t.elapsed() < Duration::from_millis(delay))
        {
            return false;
        }
        self.last = Some(Instant::now());
        let hwnd = owner as HWND;
        let Some((_, mut flags)) = sample(owner, bounds) else {
            return false;
        };
        if shared && flags.terminal {
            flags.present &= !1;
            flags.lit &= !1;
            flags.hover &= !1;
        }
        self.hovering = flags.hover != 0;
        // Only Winc's own mouse capture counts. Merely hovering never opens a tool.
        let capture = self.hovering
            && unsafe {
                let mut info = GUITHREADINFO {
                    cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                    ..Default::default()
                };
                let id = GetWindowThreadProcessId(hwnd, std::ptr::null_mut());
                id != 0 && GetGUIThreadInfo(id, &mut info) != 0 && info.hwndCapture == hwnd
            };
        self.changed(flags, capture)
    }
}

// Winc ignores a second panel toggle early in the Git opening animation.
// Remember only a reservation owned by this Run. If the window or the
// user's selection changes, abandon the release rather than toggle blindly.
pub struct Handoff {
    bounds: [i32; 4],
    target: u8,
    ready: Instant,
    sent: bool,
    settle: Duration,
}
impl Handoff {
    pub fn begin(owner: isize, bounds: [i32; 4], animate: bool) -> Option<Self> {
        let (_, f) = sample(owner, bounds)?;
        let target = f.lit & f.present & !1;
        if !f.terminal || f.lit & 1 == 0 || target == 0 {
            return None;
        }
        let settle = if animate {
            crate::motion::DURATION
        } else {
            Duration::ZERO
        };
        Some(Self {
            bounds,
            target,
            ready: Instant::now() + settle,
            sent: false,
            settle,
        })
    }
    fn still_ours(&self, bounds: [i32; 4], f: &Icons) -> bool {
        bounds == self.bounds
            && f.terminal
            && f.hover & 1 == 0
            && f.present & f.lit & 1 != 0
            && f.present & f.lit & !1 == self.target
    }
    pub fn finished(&mut self, owner: isize, pid: u32) -> bool {
        let now = Instant::now();
        if now < self.ready {
            return false;
        }
        if self.sent || now.duration_since(self.ready) > Duration::from_millis(260) {
            return true;
        }
        let Some(bounds) = host::host_rect(owner) else {
            return true;
        };
        let Some((s, f)) = sample(owner, bounds) else {
            return false;
        };
        if !self.still_ours(bounds, &f) {
            return true;
        }
        // Verify both controls in the same frame immediately before posting.
        // No retries, including when the user takes capture.
        self.sent = true;
        self.ready = now + self.settle;
        !press_verified(owner, pid, bounds, || {
            let (scale, flags) = sample(owner, bounds)?;
            (scale == s && self.still_ours(bounds, &flags)).then(|| {
                [
                    bounds[2] - (52. * s).round() as i32,
                    bounds[3] - (13. * s).round() as i32,
                ]
            })
        })
    }
}

// An explicit request to open Run can arrive while more than one native
// panel is open. Only target the buttons seen at the time of that request.
// Each can receive at most ONE click. A late click must never re-open it.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Wait,
    Fold(u8),
    Reveal,
    Cancel,
}

pub struct Switch {
    layout: [i32; 2],
    targets: Option<u8>,
    opening: Option<Destination>,
    sent: u8,
    first: Instant,
    earliest_fold: Instant,
    settle: Duration,
    quiet: Option<Instant>,
}

pub enum Reveal {
    Docked(Terminal),
    Overlay,
    Cancelled,
}

// The status strip may still show the frame before our last verified
// native click. Include that panel even if it has not lit up yet.
fn switch_targets(flags: &Icons, opening: Option<Destination>) -> u8 {
    let pending = match opening {
        Some(Destination::Git) => flags.git,
        Some(Destination::Shell) if flags.terminal => 1,
        _ => 0,
    };
    (flags.lit & flags.present & !flags.hover) | pending
}
impl Switch {
    fn defer_until(&mut self, t: Instant) {
        self.earliest_fold = self.earliest_fold.max(t);
    }
    pub fn begin(
        owner: isize,
        animate: bool,
        returning: Option<Handoff>,
        native_opening: Option<(Destination, Instant)>,
    ) -> Option<Self> {
        let bounds = host::host_rect(owner)?;
        let first = Instant::now();
        let opening = native_opening.filter(|&(_, t)| t > first);
        let mut op = Self {
            layout: [bounds[2], bounds[3]],
            targets: None,
            opening: opening.map(|(target, _)| target),
            sent: u8::from(returning.as_ref().is_some_and(|op| op.sent)),
            first,
            earliest_fold: returning.map_or(first, |op| op.ready),
            settle: if animate {
                crate::motion::DURATION
            } else {
                Duration::ZERO
            },
            quiet: None,
        };
        if let Some((_, ready)) = opening && animate {
            op.defer_until(ready);
        }
        Some(op)
    }
    fn step(&mut self, now: Instant, flags: &Icons) -> Step {
        let elapsed = now.saturating_duration_since(self.first);
        if elapsed > TIMEOUT {
            return Step::Cancel;
        }
        if now < self.earliest_fold {
            return Step::Wait;
        }
        // Keep the first reliable selection as the set of buttons we may
        // close. Hover uses the same ink as an open panel.
        if self.targets.is_none() && flags.hover & flags.present != 0 && elapsed < STATUS_WAIT {
            return Step::Wait;
        }
        let targets = *self
            .targets
            .get_or_insert_with(|| switch_targets(flags, self.opening));
        if targets == 0 && flags.lit & flags.present & !flags.hover == 0 {
            return Step::Reveal;
        }
        if elapsed < Duration::from_millis(19)
            || flags.present & targets != targets
            || flags.hover & targets != 0
        {
            self.quiet = None;
            return Step::Wait;
        }
        let on = flags.lit & flags.present & !flags.hover;
        if on & !targets != 0 {
            // The user chose another tool in the meantime.
            return Step::Cancel;
        }
        if on != 0 {
            if self.quiet.is_some() {
                return Step::Cancel;
            }
            if on & self.sent != 0 {
                return Step::Wait;
            }
            let target = 1 << on.trailing_zeros();
            self.sent |= target;
            return Step::Fold(target);
        }
        // Winc dims the status button at the beginning of the slide.
        let since = *self.quiet.get_or_insert(now);
        if now.saturating_duration_since(since) < self.settle {
            return Step::Wait;
        }
        Step::Reveal
    }
    pub fn poll(&mut self, owner: isize, pid: u32, size: &mut Size) -> Option<Reveal> {
        let Some(bounds) = host::host_rect(owner) else {
            return Some(Reveal::Cancelled);
        };
        let elapsed = self.first.elapsed();
        if self.layout != [bounds[2], bounds[3]] || elapsed > TIMEOUT {
            return Some(Reveal::Cancelled);
        }
        let Some((scale, flags)) = sample(owner, bounds) else {
            // A repaint can temporarily blank the strip. Allow extra time
            // when we have already been asked to fold a native tool.
            if self.targets.is_none() {
                self.defer_until(self.first + self.settle);
            }
            return (self.targets.is_none()
                && self.opening.is_none()
                && elapsed >= STATUS_WAIT
                && Instant::now() >= self.earliest_fold)
                .then_some(Reveal::Overlay);
        };
        let supported = Terminal::dock_supported(owner, bounds, scale);
        if supported && !flags.terminal && self.targets.is_none() && elapsed < STATUS_WAIT {
            self.defer_until(self.first + self.settle);
            return None;
        }
        match self.step(Instant::now(), &flags) {
            Step::Wait => None,
            Step::Reveal => {
                let settled = self.quiet.map_or(self.first, |start| start + self.settle);
                if supported
                    && (!flags.terminal || flags.hover & 1 != 0)
                    && settled.elapsed() < STATUS_WAIT
                {
                    return None;
                }
                // Reserve from the same frame that confirmed the hand-off.
                // Sampling again here could see the next transition instead.
                let terminal = supported
                    .then(|| Terminal::reserve(owner, pid, *size, bounds, scale, &flags))
                    .flatten();
                Some(terminal.map_or(Reveal::Overlay, Reveal::Docked))
            }
            Step::Cancel => Some(Reveal::Cancelled),
            Step::Fold(slot) => {
                if slot == 1 && flags.terminal {
                    size.remember_open(owner, bounds, scale);
                }
                if toggle_button(owner, pid, bounds, scale, slot, true) {
                    None
                } else {
                    Some(Reveal::Cancelled)
                }
            }
        }
    }
}

// Stock Winc has no panel API. Address the verified status toggle in this
// editor only. Never move the system pointer, broadcast input, use a user
// keybinding, or click a tab's close button. A hover also brightens the
// icon, so a hovered button must never be treated as proof of an open tool.
pub(crate) fn toggle_button(
    owner: isize,
    pid: u32,
    bounds: [i32; 4],
    scale: f64,
    slot: u8,
    expect_open: bool,
) -> bool {
    let [_, _, w, h] = bounds;
    let Some((_, dist)) = SLOTS.into_iter().find(|&(bit, _)| bit == slot) else {
        return false;
    };
    press_verified(owner, pid, bounds, || {
        let (s, f) = sample(owner, bounds)?;
        let px = |n: f64| (n * scale).round() as i32;
        (s == scale && can_toggle(&f, slot, expect_open)).then(|| [w - px(dist), h - px(13.)])
    })
}

pub(crate) fn git_distance(slot: u8) -> Option<f64> {
    SLOTS.into_iter().find_map(|(bit, dist)| (bit == slot && bit != 1).then_some(dist))
}

fn can_open_git(f: &Icons, slot: u8) -> bool {
    f.terminal && f.git == slot && f.present & !f.hover & slot != 0 && f.lit == 0
}

// Complete one explicit Git click after the borrowed terminal has folded.
// Another dock or a moved clock invalidates the original click.
pub(crate) fn open_git(owner: isize, pid: u32, bounds: [i32; 4], slot: u8) -> bool {
    press_verified(owner, pid, bounds, || {
        let dist = git_distance(slot)?;
        let (scale, f) = sample(owner, bounds)?;
        let px = |n: f64| (n * scale).round() as i32;
        can_open_git(&f, slot).then(|| [bounds[2] - px(dist), bounds[3] - px(13.)])
    })
}

// Revalidate the host, mouse capture and the requested control together.
// The resolver must identify the control in the current frame. No guessed
// coordinates, global input or retries if the host changes underneath us.
pub(crate) fn press_verified(
    owner: isize,
    pid: u32,
    bounds: [i32; 4],
    resolve: impl FnOnce() -> Option<[i32; 2]>,
) -> bool {
    let hwnd = owner as HWND;
    let [_, _, w, h] = bounds;
    if pid == 0
        || host::pid(hwnd) != pid
        || !host::winc(pid)
        || host::host_rect(owner) != Some(bounds)
        || w > 32767
        || h > 32767
    {
        return false;
    }
    unsafe {
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let thread = GetWindowThreadProcessId(hwnd, std::ptr::null_mut());
        if thread == 0
            || GetGUIThreadInfo(thread, &mut info) == 0
            || !info.hwndCapture.is_null()
            || !info.hwndMenuOwner.is_null()
            || !info.hwndMoveSize.is_null()
            || GetAncestor(hwnd, GA_ROOT) != hwnd
            || windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled(hwnd) == 0
        {
            return false;
        }
        // Re-read just before dispatch. A disappearing module or an icon
        // dimmed by a simultaneous manual click invalidates the operation.
        let Some([x, y]) = resolve() else {
            return false;
        };
        if !(0..w).contains(&x) || !(0..h).contains(&y) || host::host_rect(owner) != Some(bounds) {
            return false;
        }
        let pos = ((y << 16) | x) as isize;
        if PostMessageW(hwnd, WM_MOUSEMOVE, 0, pos) == 0
            || PostMessageW(hwnd, WM_LBUTTONDOWN, 1, pos) == 0
        {
            return false;
        }
        let released = PostMessageW(hwnd, WM_LBUTTONUP, 0, pos) != 0;
        // Clear Winc's virtual hover without moving the physical pointer.
        PostMessageW(hwnd, WM_MOUSEMOVE, 0, ((y << 16) | (w - 2)) as isize);
        released
    }
}
fn can_toggle(f: &Icons, slot: u8, expect_open: bool) -> bool {
    f.present & !f.hover & slot != 0
        && (f.lit & slot != 0) == expect_open
        && (expect_open || (slot == 1 && f.terminal && (f.lit & f.present & !1) == 0))
}
pub(crate) fn sample(owner: isize, [x, y, w, h]: [i32; 4]) -> Option<(f64, Icons)> {
    let scale = crate::terminal::scale(owner);
    let px = |n: f64| (n * scale).round() as i32;
    let hwnd = owner as HWND;
    let (width, height) = (px(130.), px(22.));
    let mut pt = POINT::default();
    let mouse = unsafe { GetCursorPos(&mut pt) != 0 && WindowFromPoint(pt) == hwnd };
    let cursor = mouse.then_some((
        ((x + w - pt.x) as f64) / scale,
        ((y + h - pt.y) as f64) / scale,
    ));
    let mut image = Surface::sample(hwnd, w - width, h - px(13.) - height / 2, width, height)?;
    Some((scale, icons(image.pixels(), width, height, scale, cursor)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn s(lit: u8, hover: u8) -> Icons {
        Icons {
            terminal: true,
            git: 2,
            present: 7,
            lit,
            hover,
        }
    }

    fn switching(targets: u8) -> Switch {
        Switch {
            layout: [1060, 670],
            targets: Some(targets),
            opening: None,
            sent: 0,
            first: Instant::now(),
            earliest_fold: Instant::now(),
            settle: crate::motion::DURATION,
            quiet: None,
        }
    }

    #[test]
    fn release_only_the_original_reservation_while_git_remains_selected() {
        let bounds = [30, 30, 1280, 850];
        let op = Handoff {
            bounds,
            target: 2,
            ready: Instant::now(),
            sent: false,
            settle: crate::motion::DURATION,
        };
        assert!(op.still_ours(bounds, &s(3, 0)));
        assert!(!op.still_ours(bounds, &s(3, 1)));
        for lit in [0, 1, 2, 5, 7] {
            assert!(!op.still_ours(bounds, &s(lit, 0)));
        }
        assert!(!op.still_ours([30, 30, 1280, 760], &s(3, 0)));
        let mut flags = s(3, 0);
        flags.terminal = false;
        assert!(!op.still_ours(bounds, &flags));
    }
    #[test]
    fn a_return_between_git_dispatch_and_paint_waits_for_the_same_clock() {
        assert_eq!(switch_targets(&s(0, 0), None), 0);
        assert_eq!(switch_targets(&s(0, 0), Some(Destination::Git)), 2);
        assert_eq!(switch_targets(&s(3, 0), None), 3);
        let mut op = switching(2);
        let at = op.first;
        op.defer_until(at + crate::motion::DURATION);
        assert_eq!(op.step(at + Duration::from_millis(40), &s(0, 0)), Step::Wait);
        assert_eq!(op.step(at + Duration::from_millis(230), &s(2, 0)), Step::Fold(2));
        // The user explicitly picked Terminal after requesting Run.
        assert_eq!(op.step(at + Duration::from_millis(260), &s(1, 0)), Step::Cancel);
    }
    #[test]
    fn rapid_return_waits_for_opening_before_folding_git_once() {
        let mut op = switching(2);
        let t = op.first;
        op.defer_until(t + Duration::from_millis(170));
        op.defer_until(t + Duration::from_millis(40));
        for ms in [20, 80, 160] {
            assert_eq!(op.step(t + Duration::from_millis(ms), &s(2, 0)), Step::Wait);
            assert_eq!(op.sent, 0);
        }
        assert_eq!(
            op.step(t + Duration::from_millis(175), &s(2, 0)),
            Step::Fold(2)
        );
        assert_eq!(
            op.step(t + Duration::from_millis(190), &s(2, 0)),
            Step::Wait
        );
        assert_eq!(
            op.step(t + Duration::from_millis(210), &s(0, 0)),
            Step::Wait
        );
        assert_eq!(
            op.step(t + Duration::from_millis(420), &s(0, 0)),
            Step::Reveal
        );
    }
    #[test]
    fn first_unambiguous_frame_establishes_the_switch_targets() {
        let mut op = switching(0);
        op.targets = None;
        let t = op.first;
        assert_eq!(
            op.step(t + Duration::from_millis(30), &s(2, 2)),
            Step::Wait
        );
        assert_eq!(op.targets, None);
        assert_eq!(
            op.step(t + Duration::from_millis(65), &s(2, 0)),
            Step::Fold(2)
        );
        assert_eq!(op.targets, Some(2));
        assert_eq!(
            op.step(t + Duration::from_millis(85), &s(0, 0)),
            Step::Wait
        );
        assert_eq!(
            op.step(t + Duration::from_millis(285), &s(0, 0)),
            Step::Reveal
        );
    }
    #[test]
    fn transition_frames_do_not_freeze_the_initial_selection() {
        let mut op = switching(0);
        op.targets = None;
        let start = op.first;
        op.defer_until(start + crate::motion::DURATION);
        for (ms, lit) in [(20, 0), (115, 1), (190, 0)] {
            assert_eq!(
                op.step(start + Duration::from_millis(ms), &s(lit, 0)),
                Step::Wait
            );
            assert_eq!(op.targets, None);
        }
        assert_eq!(
            op.step(start + Duration::from_millis(205), &s(2, 0)),
            Step::Fold(2)
        );
    }
    #[test]
    fn existing_terminal_does_not_dismiss_fallback_or_mask_new_opens() {
        let mut p = Panels::default();
        p.reset();
        p.terminal_already_open();
        assert!(!p.changed(s(1, 0), false));
        assert!(!p.changed(s(1, 0), false));
        assert!(!p.changed(s(0, 0), false));
        assert!(!p.changed(s(1, 0), false));
        assert!(p.changed(s(1, 0), false));
        p.terminal_already_open();
        assert!(!p.changed(s(3, 0), false));
        assert!(p.changed(s(3, 0), false));
    }
    #[test]
    fn git_click_requires_the_same_clock_and_all_panels_closed() {
        for (slot, distance) in [(2, 83.), (4, 115.)] {
            let mut f = s(0, 0);
            f.git = slot;
            assert_eq!(git_distance(slot), Some(distance));
            assert!(can_open_git(&f, slot));
            assert!(!can_open_git(&f, 6 - slot));
            for lit in [1, 2, 4, 7] {
                f.lit = lit;
                assert!(!can_open_git(&f, slot));
            }
            f.lit = 0;
            f.hover = slot;
            assert!(!can_open_git(&f, slot));
            f.hover = 0;
            f.git = 0;
            assert!(!can_open_git(&f, slot));
        }
        for slot in [0, 1, 3, 6] {
            assert_eq!(git_distance(slot), None);
        }
    }
    #[test]
    fn terminal_open_is_gated_by_shape_state_and_hover() {
        assert!(can_toggle(&s(0, 0), 1, false));
        assert!(!can_toggle(&s(1, 0), 1, false));
        assert!(!can_toggle(&s(0, 1), 1, false));
        assert!(!can_toggle(&s(0, 0), 2, false));
        assert!(!can_toggle(&s(2, 0), 1, false));
        let mut f = s(0, 0);
        f.terminal = false;
        assert!(!can_toggle(&f, 1, false));
    }
    #[test]
    fn run_waits_for_both_terminal_and_git_to_finish_folding() {
        for git in [2, 4] {
            let both = 1 | git;
            let mut op = switching(switch_targets(&s(both, 0), None));
            let start = op.first;
            let t = |n| start + Duration::from_millis(n);
            assert_eq!(op.step(t(25), &s(both, 0)), Step::Fold(1));
            assert_eq!(op.step(t(40), &s(both, 0)), Step::Wait);
            assert_eq!(op.step(t(60), &s(git, 0)), Step::Fold(git));
            assert_eq!(op.step(t(90), &s(0, 0)), Step::Wait);
            assert_eq!(op.step(t(289), &s(0, 0)), Step::Wait);
            assert_eq!(op.step(t(290), &s(0, 0)), Step::Reveal);
            assert_eq!(op.sent, both);
        }
    }
    #[test]
    fn returning_to_run_before_the_shell_paints_does_not_reopen_it() {
        assert_eq!(switch_targets(&s(1, 0), None), 1);
        assert_eq!(switch_targets(&s(1, 1), None), 0);
        let mut op = switching(switch_targets(&s(0, 0), Some(Destination::Shell)));
        let start = op.first;
        let t = |n| start + Duration::from_millis(n);
        op.defer_until(t(200));
        assert_eq!(op.step(t(35), &s(0, 0)), Step::Wait);
        assert_eq!(op.step(t(160), &s(1, 0)), Step::Wait);
        assert_eq!(op.step(t(210), &s(1, 0)), Step::Fold(1));
        assert_eq!(op.step(t(240), &s(0, 0)), Step::Wait);
        assert_eq!(op.step(t(440), &s(0, 0)), Step::Reveal);
        assert_eq!(op.sent, 1);
    }
    #[test]
    fn switch_waits_for_native_fold_and_never_double_clicks() {
        for bit in [1, 2, 4] {
            let mut op = switching(bit);
            let start = op.first;
            let t = |n| start + Duration::from_millis(n);
            assert_eq!(op.step(t(4), &s(bit, 0)), Step::Wait);
            assert_eq!(op.step(t(30), &s(bit, bit)), Step::Wait);
            assert_eq!(op.step(t(50), &s(bit, 0)), Step::Fold(bit));
            assert_eq!(op.step(t(60), &s(bit, 0)), Step::Wait);
            assert_eq!(op.step(t(70), &s(0, 0)), Step::Wait);
            assert_eq!(op.step(t(260), &s(0, 0)), Step::Wait);
            assert_eq!(op.step(t(270), &s(0, 0)), Step::Reveal);
        }
    }

    #[test]
    fn both_panels_and_manual_changes() {
        let mut op = switching(3);
        let start = op.first;
        let t = |n| start + Duration::from_millis(n);
        assert_eq!(op.step(t(30), &s(3, 0)), Step::Fold(1));
        assert_eq!(op.step(t(60), &s(2, 0)), Step::Fold(2));
        assert_eq!(op.step(t(80), &s(0, 0)), Step::Wait);
        assert_eq!(op.step(t(140), &s(1, 0)), Step::Cancel);
        let mut op = switching(2);
        let start = op.first;
        assert_eq!(
            op.step(start + Duration::from_millis(28), &s(1, 0)),
            Step::Cancel
        );
        assert_eq!(
            op.step(start + Duration::from_secs(1), &s(2, 0)),
            Step::Cancel
        );
        assert_eq!(op.sent, 0);
    }
    #[test]
    fn recognize_terminal_and_git_in_dark_and_light_themes() {
        for (bg, dim, active) in [(23, 156, 216), (246, 125, 50)] {
            for (terminal, git) in [(false, false), (true, false), (false, true)] {
                let mut band = vec![(bg as u32) << 8; 130 * 22];
                let mut mark = |cx: i32, x: i32, y: i32, on: bool| {
                    band[((11 + y) * 130 + 130 - cx + x) as usize] =
                        ((if on { active } else { dim }) as u32) << 8;
                };
                for x in -5..=5 {
                    mark(21, x, 0, false);
                }
                for y in -5..=5 {
                    for x in [-7, 7] {
                        mark(52, x, y, terminal);
                    }
                }
                for y in [-6, 6] {
                    for x in -5..=5 {
                        mark(52, x, y, terminal);
                    }
                }
                for (x, y) in [(0, -2), (0, 0), (-5, -4), (0, -6), (0, 6), (6, 0)] {
                    mark(83, x, y, git);
                }
                let f = icons(&band, 130, 22, 1., None).unwrap();
                assert_eq!(f.present, 3);
                assert_eq!(f.git, 2);
                assert_eq!(f.lit, u8::from(terminal) | u8::from(git) << 1);
                // Move the clock one slot to the left and replace it with
                // a second frame. The frame must never receive Git clicks.
                for row in band.chunks_exact_mut(130) {
                    row.copy_within(39..56, 7);
                    row.copy_within(70..87, 39);
                }
                let f = icons(&band, 130, 22, 1., None).unwrap();
                assert_eq!(f.git, 4);
                assert_eq!(f.present, 7);
                for row in band.chunks_exact_mut(130) {
                    row[7..24].fill((bg as u32) << 8);
                }
                let f = icons(&band, 130, 22, 1., None).unwrap();
                assert_eq!(f.git, 0);
                assert_eq!(f.present, 3);
            }
        }
    }
    #[test]
    fn yield_only_to_a_new_panel() {
        for bit in [1, 2, 4] {
            let mut watch = Panels::default();
            assert!(!watch.changed(s(0, 0), false));
            assert!(!watch.changed(s(bit, bit), false));
            assert!(!watch.changed(s(bit, bit), false));
            assert!(!watch.changed(s(0, 0), false));
            assert!(!watch.changed(s(bit, 0), false));
            assert!(watch.changed(s(bit, 0), false));
            watch.reset();
            assert!(!watch.changed(s(bit, 0), false));
            assert!(watch.changed(s(bit, 0), false));
            assert!(!watch.changed(s(0, 0), false));
            assert!(!watch.changed(s(bit, bit), true));
            assert!(watch.changed(s(bit, bit), false));
        }
    }
}
