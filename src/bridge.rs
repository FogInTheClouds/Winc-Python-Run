//! Winc.BottomPanel.V1 (Windows x64). The host reserves full-width bottom space and
//! sends measurements, never a file, process, command line or input event.
use crate::App;
use std::time::{Duration, Instant};
use windows_sys::{
    Win32::{Foundation::HWND, UI::WindowsAndMessaging::*},
    w,
};

#[derive(Default)]
pub struct Bridge {
    pub attached: bool,
    pub wanted: bool,
    generation: usize,
    wait: Option<Instant>,
    fast: Option<Instant>,
}
fn request(height: i32, open: bool, full: bool) -> usize {
    let h = if height > 0 {
        height.clamp(180, 2400)
    } else {
        340
    };
    ((h as usize) << 2) | usize::from(open) | (usize::from(full && open) << 1)
}
fn values(word: u64) -> [i32; 4] {
    [0, 16, 32, 48].map(|n| ((word >> n) & 65535) as i32)
}
fn unpack(bounds: u64, state: u64) -> Option<([i32; 7], bool)> {
    let [x, y, w, room] = values(bounds);
    let [h, shown, open, full] = values(state);
    if open > 1 || full > 1 || shown > h || h > room || (shown > 0 && w == 0) {
        return None;
    }
    Some(([x, y, w, room, h, shown, full], open != 0))
}
impl Bridge {
    pub fn fast(&self) -> bool {
        self.fast
            .is_some_and(|t| t.elapsed() < Duration::from_millis(320))
    }
}
impl App {
    pub fn wants_panel(&self) -> bool {
        if self.bridge.attached {
            self.bridge.wanted
        } else {
            self.is_open()
                || self.switching.is_some()
                || self.folding.as_ref().is_some_and(|f| f.target == crate::terminal::Destination::Run)
                || (!self.collapsed && self.terminal.as_ref().is_some_and(|t| t.probing))
        }
    }
    pub fn offer(&mut self, open: bool, full: bool) -> bool {
        if self.native.active || !self.docked() || self.owner_gone() {
            return false;
        }
        let Some(dock) = &self.embed else {
            return false;
        };
        let owner = self.owner as HWND;
        let child = dock.hwnd;
        unsafe {
            if GetPropW(owner, w!("Winc.BottomPanel.V1")) as usize != 1 || GetParent(child) != owner
            {
                return false;
            }
            let data = request(self.settings.height, open, full);
            if SetPropW(child, w!("Winc.BottomPanel.V1.Request"), data as _) == 0
                || SetPropW(owner, w!("Winc.BottomPanel.V1.Pending"), child) == 0
            {
                return false;
            }
            PostMessageW(owner, WM_NULL, 0, 0);
        }
        self.bridge.attached = true;
        self.bridge.wanted = open;
        self.bridge.wait = Some(Instant::now());
        self.bridge.fast = self.bridge.wait;
        self.switching = None;
        self.slide = None;
        true
    }
    pub fn poll_panel(&mut self) {
        if !self.bridge.attached {
            return;
        }
        let Some(dock) = &self.embed else { return };
        let h = dock.hwnd;
        let generation = unsafe { GetPropW(h, w!("Winc.BottomPanel.V1.Frame")) as usize };
        if generation == 0 || generation == self.bridge.generation || !generation.is_multiple_of(2)
        {
            if self
                .bridge
                .wait
                .is_some_and(|t| t.elapsed() > Duration::from_secs(3))
            {
                self.bridge.wait = None;
                self.bridge.wanted = !self.collapsed;
                // A patched host can decline a request (e.g. a revoked grant).
                // Do not bypass it by covering the editor with a legacy overlay.
                if generation == 0 && self.collapsed {
                    self.error("Winc 未分配底部面板，请检查插件是否仍已启用。");
                }
            }
            return;
        }
        let (bounds, state, preferred) = unsafe {
            let a = GetPropW(h, w!("Winc.BottomPanel.V1.Bounds")) as usize as u64;
            let b = GetPropW(h, w!("Winc.BottomPanel.V1.State")) as usize as u64;
            let height = GetPropW(h, w!("Winc.BottomPanel.V1.Height")) as usize;
            if GetPropW(h, w!("Winc.BottomPanel.V1.Frame")) as usize != generation {
                return;
            }
            (a, b, height)
        };
        let Some((frame, open)) = unpack(bounds, state) else {
            return;
        };
        self.bridge.generation = generation;
        self.bridge.wait = None;
        self.bridge.wanted = open;
        self.bridge.fast = Some(Instant::now());
        // Only persist the host's requested logical height. A temporary
        // clamp when the window is short must not overwrite the preference.
        if (180..=2400).contains(&preferred) && self.settings.height != preferred as i32 {
            self.settings.height = preferred as i32;
            self.last_save = Some(Instant::now());
        }
        self.apply_frame(frame);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn host_requests_are_absolute_and_bounded() {
        assert_eq!(request(413, true, false), 413 << 2 | 1);
        assert_eq!(request(1, false, true), 180 << 2);
        assert_eq!(request(0, true, true), 340 << 2 | 3);
        assert_eq!(request(9999, true, false), 2400 << 2 | 1);
    }
    #[test]
    fn reject_inconsistent_host_geometry() {
        assert_eq!(unpack(0, 0), Some(([0; 7], false)));
        assert!(unpack(0, 1).is_none());
        assert!(unpack(600 << 48 | 900 << 32, 500 | 501 << 16).is_none());
        assert!(unpack(600 << 48 | 900 << 32, 500 | 501 << 32).is_none());
        assert_eq!(
            unpack(
                600 << 48 | 900 << 32 | 46 << 16 | 303,
                413 | 202 << 16 | 1 << 32
            ),
            Some(([303, 46, 900, 600, 413, 202, 0], true))
        );
    }
}
