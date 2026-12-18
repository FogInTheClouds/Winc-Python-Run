//! Winc 0.3.601 uses a 200 ms cubic ease-out for its bottom terminal.
//! New targets start at the current position, including on mid-slide reversals.
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

pub const DURATION: Duration = Duration::from_millis(200);
// Winc paints its toolbar on a later frame than the posted click. Keep Run
// ahead while growing and let Winc move away first while shrinking.
const LEAD: Duration = Duration::from_millis(34);

fn ease(elapsed: Duration) -> f32 {
    cubic(elapsed.as_secs_f32() / DURATION.as_secs_f32())
}

fn cubic(t: f32) -> f32 {
    1. - (1. - t.min(1.)).powi(3)
}

// Window regions and layered pixels are submitted separately. Aim to
// present them together just after vblank, leaving time for composition.
// Keep processing input while waiting for the next frame.
pub fn resize_deadline(start: Instant) -> Option<Instant> {
    use windows_sys::Win32::{
        Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo},
        System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
    };
    let mut info = DWM_TIMING_INFO {
        cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    let (mut ticks, mut hz) = (0, 0);
    unsafe {
        if DwmGetCompositionTimingInfo(std::ptr::null_mut(), &mut info) < 0
            || QueryPerformanceFrequency(&mut hz) == 0
            || QueryPerformanceCounter(&mut ticks) == 0
        {
            return None;
        }
    }
    let now = Instant::now();
    let period = info.qpcRefreshPeriod as i64;
    if hz <= 0 || period <= 0 || !(48..=240).contains(&(hz / period)) {
        return None;
    }
    let phase = (ticks - info.qpcVBlank as i64).rem_euclid(period);
    let refresh = Duration::from_secs_f64(period as f64 / hz as f64);
    let delay = Duration::from_secs_f64((period - phase) as f64 / hz as f64);
    Some(next_refresh(start, now, refresh, delay))
}

fn next_refresh(start: Instant, now: Instant, refresh: Duration, delay: Duration) -> Instant {
    // A frame crossing vblank can run again immediately. A message that
    // woke the loop just before vblank must not cause two back-to-back ticks.
    let work = now - start;
    if work >= refresh {
        return now;
    }
    // Repainting the animated toolbar takes longer than copying a cached
    // divider. Budget that time before the next refresh, with a cap so one
    // expensive paint cannot move the next tick too far forward.
    let lead = work.min(refresh / 3);
    let next = now + delay - lead;
    if next - start < refresh / 2 {
        next + refresh
    } else {
        next.max(now)
    }
}

// Winc owns the native snap. This only moves Run's visible edge and the
// space reserved for the system buttons. The pointer may change direction
// or keep moving during the transition, so sample the destination each tick.
#[derive(Clone, Copy)]
pub struct DragTransition {
    from: (i32, u16),
    start: Instant,
    duration: Duration,
}
impl DragTransition {
    pub fn snap(from: (i32, u16), growing: bool, now: Instant) -> Self {
        let distance = if growing { 1000 - from.1 } else { from.1 };
        let remaining = (f32::from(distance) / 1000.).cbrt();
        Self {
            from,
            start: if growing { now } else { now + Duration::from_millis(14) },
            duration: DURATION.mul_f32(remaining),
        }
    }
    pub fn settle(from: (i32, u16), now: Instant, previous: Option<Self>) -> Self {
        // Retarget an in-flight restore from its current pixels. Do not
        // shorten the host's animation when the mouse is released early.
        let start = previous.map_or(now, |t| t.start.max(now));
        let remaining = previous.map_or(Duration::ZERO, |t| {
            (t.start + t.duration).saturating_duration_since(start)
        });
        Self { from, start, duration: remaining.max(Duration::from_millis(110)) }
    }
    pub fn done(self, now: Instant) -> bool {
        now >= self.start + self.duration
    }
    pub fn frame(self, now: Instant, to: (i32, u16)) -> (i32, u16) {
        if self.done(now) {
            return to;
        }
        if now <= self.start {
            return self.from;
        }
        let t = cubic((now - self.start).as_secs_f32() / self.duration.as_secs_f32());
        let lerp = |a: i32, b: i32| a + ((b - a) as f32 * t).round() as i32;
        (lerp(self.from.0, to.0), lerp(self.from.1.into(), to.1.into()) as u16)
    }
}

#[derive(Clone, Copy)]
pub struct Resize {
    split: i32,
    full: i32,
    growing: bool,
    start: Instant,
}
impl Resize {
    pub fn new(split: i32, full: i32, growing: bool, now: Instant) -> Self {
        Self {
            split: split.clamp(1, full),
            full,
            growing,
            start: if growing { now } else { now + LEAD },
        }
    }
    pub fn can_expand_host(self, now: Instant) -> bool {
        self.growing && now.saturating_duration_since(self.start) >= LEAD
    }
    // The same fraction controls both the top edge and the title bar's
    // horizontal clearance for the editor's system buttons.
    pub fn frame(self, now: Instant) -> (i32, u16) {
        let t = ease(now.saturating_duration_since(self.start));
        let share = if self.growing { t } else { 1. - t };
        (
            self.split + ((self.full - self.split) as f32 * share).round() as i32,
            (share * 1000.).round() as u16,
        )
    }
}

pub struct Slide {
    from: f32,
    to: f32,
    started: Option<Instant>,
}
impl Slide {
    pub fn new(from: f32, opening: bool) -> Self {
        Self {
            from,
            to: if opening { 1. } else { 0. },
            started: None,
        }
    }
    // Showing and focusing the panel can take a frame or more. Start the
    // clock only once the initial position and clip have both been applied.
    pub fn begin_if_ready(&mut self, now: Instant) {
        self.started.get_or_insert(now);
    }
    pub fn value(&self, now: Instant) -> f32 {
        let Some(start) = self.started else {
            return self.from;
        };
        self.from + (self.to - self.from) * ease(now.saturating_duration_since(start))
    }
    pub fn done(&self, now: Instant) -> bool {
        self.started
            .is_some_and(|start| now.saturating_duration_since(start) >= DURATION)
    }
    // Give Run a few frames' lead over the host. The shell must always
    // travel behind an already presented surface, even on a reversal.
    pub fn can_start_host(&self, now: Instant) -> bool {
        self.started.is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_millis(55))
    }
}

// Read only the host's UI preference on a panel transition, never during frames.
pub fn config(owner: u32) -> Option<PathBuf> {
    let portable = crate::host::image(owner)?.parent()?.join("data");
    if portable.is_dir() {
        Some(portable.join("config.json"))
    } else {
        Some(PathBuf::from(std::env::var_os("APPDATA")?).join("Winc/config.json"))
    }
}
pub fn enabled(path: Option<&std::path::Path>) -> bool {
    path.and_then(|p| std::fs::read(p).ok())
        .and_then(|s| {
            serde_json::from_slice::<serde_json::Value>(
                s.strip_prefix(&[239, 187, 191]).unwrap_or(&s),
            )
            .ok()
        })
        .and_then(|v| v.get("ui")?.get("animations")?.as_bool())
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn drag_pacing_counts_time_spent_painting_and_skips_missed_deadlines() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let next = |paint, delay| next_refresh(start, start + ms(paint), ms(8), ms(delay));
        assert_eq!(next(2, 5), start + ms(5));
        assert_eq!(next(1, 1), start + ms(9));
        assert_eq!(next(9, 7), start + ms(9));
    }
    #[test]
    fn maximize_and_restore_cover_the_host_for_the_full_transition() {
        let start = Instant::now();
        let up = Resize::new(474, 1008, true, start);
        let down = Resize::new(474, 1008, false, start);
        assert!(!up.can_expand_host(start));
        assert!(up.can_expand_host(start + LEAD));
        assert_eq!(up.frame(start), (474, 0));
        assert_eq!(up.frame(start + DURATION), (1008, 1000));
        assert_eq!(down.frame(start + LEAD), (1008, 1000));
        assert_eq!(down.frame(start + LEAD + DURATION), (474, 0));
        let mut prev = (474, 1008);
        for ms in 1..=200 {
            let now = start + Duration::from_millis(ms);
            let (a, x) = up.frame(now);
            let (b, y) = down.frame(now + LEAD);
            assert!(a >= prev.0 && b <= prev.1);
            assert!(a >= up.frame(now - LEAD).0 && down.frame(now).0 >= b);
            assert_eq!(x + y, 1000);
            prev = (a, b);
        }
    }
    #[test]
    fn run_leads_the_native_reveal_and_can_reverse_mid_slide() {
        let start = Instant::now();
        let mut up = Slide::new(0., true);
        assert!(!up.can_start_host(start));
        up.begin_if_ready(start);
        assert!(!up.can_start_host(start + Duration::from_millis(16)));
        let now = start + Duration::from_millis(66);
        assert!(up.can_start_host(now));
        let at = up.value(now);
        assert!((0.5..1.).contains(&at));
        let mut down = Slide::new(at, false);
        down.begin_if_ready(now);
        assert_eq!(down.value(now), at);
        assert!(down.value(now + Duration::from_millis(50)) < at);
    }
    #[test]
    fn preparing_the_window_does_not_consume_the_first_frames() {
        let now = Instant::now();
        let mut s = Slide::new(0., true);
        let ready = now + 3 * DURATION;
        assert_eq!(s.value(ready), 0.);
        assert!(!s.done(ready));
        s.begin_if_ready(ready);
        s.begin_if_ready(ready + DURATION / 2);
        assert_eq!(s.value(ready + DURATION / 2), 0.875);
        assert!(s.done(ready + DURATION));
    }
    #[test]
    fn toggle_respects_host_animation_preference() {
        let path =
            std::env::temp_dir().join(format!("winc-run-motion-{}.json", std::process::id()));
        assert!(enabled(None));
        std::fs::write(&path, "\u{feff}{\"ui\":{\"animations\":false}}").unwrap();
        assert!(!enabled(Some(&path)));
        std::fs::write(&path, r#"{"ui":{"animations":true}}"#).unwrap();
        assert!(enabled(Some(&path)));
        std::fs::write(&path, b"{}").unwrap();
        assert!(enabled(Some(&path)));
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn terminal_timing_and_reversal_are_continuous() {
        let now = Instant::now();
        let mut opening = Slide::new(0., true);
        opening.begin_if_ready(now);
        assert_eq!(opening.value(now), 0.);
        let mid = now + DURATION / 2;
        assert_eq!(opening.value(mid), 0.875);
        assert!(!opening.done(mid));
        assert!(opening.done(now + DURATION));
        assert_eq!(opening.value(now + DURATION), 1.);
        let mut reverse = Slide::new(opening.value(mid), false);
        reverse.begin_if_ready(mid);
        assert_eq!(reverse.value(mid), opening.value(mid));
        assert_eq!(reverse.value(mid + DURATION / 2), 0.109375);
        assert_eq!(reverse.value(mid + DURATION), 0.);
        let mut back = Slide::new(reverse.value(mid + DURATION / 2), true);
        back.begin_if_ready(mid + DURATION / 2);
        assert_eq!(
            back.value(mid + DURATION / 2),
            reverse.value(mid + DURATION / 2)
        );
        assert_eq!(back.value(mid + 2 * DURATION), 1.);
    }
}
