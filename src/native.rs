//! Private I/O for the bundled Winc build. The original plugin never opens
//! these pipes. No document contents, output or keyboard input cross them.
use super::{App, Request, host};
use std::{
    io::{self, BufRead, Write},
    path::Path,
    thread,
    time::Instant,
};
use windows_sys::Win32::Foundation::HWND;

pub fn verify_owner(owner: isize) -> bool {
    let Some(exe) = host::image(host::pid(owner as HWND)) else {
        return false;
    };
    let Some(dir) = exe.parent() else {
        return false;
    };
    exe.file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("winc.exe"))
        && std::env::current_exe()
            .ok()
            .is_some_and(|helper| helper.parent() == Some(dir.join("Run").as_path()))
}

#[derive(Default)]
pub struct Native {
    pub active: bool,
    started: bool,
    live: Option<bool>,
    floating: Option<bool>,
}

impl Native {
    pub fn emit(&self, line: &str) {
        if self.active && !line.contains(['\n', '\r']) {
            let mut out = io::stdout().lock();
            let _ = writeln!(out, "{line}").and_then(|_| out.flush());
        }
    }
    pub fn selected(&self, exe: &Path) {
        if self.active {
            self.emit(&format!("python {}", exe.display()));
        }
    }
    pub fn state(&mut self, running: bool, floating: Option<bool>) {
        if !self.active {
            return;
        }
        if self.live != Some(running) {
            self.live = Some(running);
            self.emit(if running { "running 1" } else { "running 0" });
        }
        if self.floating != floating {
            self.floating = floating;
            self.emit(match floating {
                Some(true) => "float 1",
                Some(false) => "float 0",
                None => "dock",
            });
        }
    }
}

fn parse_frame(text: &str) -> Option<[i32; 7]> {
    let mut numbers = text.split_whitespace();
    let mut frame = [0; 7];
    for v in &mut frame {
        *v = numbers
            .next()?
            .parse::<i32>()
            .ok()
            .filter(|v| (0..=65536).contains(v))?;
    }
    let [_, _, w, room, height, visible, full] = frame;
    if numbers.next().is_some()
        || full > 1
        || visible > height
        || height > room
        || (visible > 0 && w == 0)
    {
        return None;
    }
    Some(frame)
}

impl App {
    pub(super) fn apply_frame(&mut self, [x, y, w, room, height, visible, full]: [i32; 7]) {
        let (Some(dock), Some(web)) = (&self.embed, &self.panel) else {
            return;
        };
        let hidden = visible == 0;
        let was_hidden = self.collapsed;
        self.collapsed = hidden;
        if hidden {
            if !was_hidden {
                dock.show(web, false);
            }
        } else {
            let scale = host::scale(self.owner);
            dock.place(web, [x, y, w, room], height, scale, self.bridge.attached);
            dock.translate(web, height - visible);
            self.popup
                .sync(self.owner, dock.hwnd, Some(dock.inset()), dock.controls());
            dock.present(web);
            if was_hidden || !dock.visible() {
                dock.show(web, true);
                if was_hidden {
                    let _ = web.focus();
                }
            }
        }
        if self.expanded != (full != 0) {
            self.expanded = full != 0;
            self.prefs();
        }
    }
    pub(super) fn native_ready(&mut self) {
        if !self.native.active || self.native.started {
            return;
        }
        self.native.started = true;
        let proxy = self.proxy.clone();
        // Start consuming requests only once the page has registered its
        // receive function. Pipe buffering retains clicks during startup.
        thread::spawn(move || {
            for line in io::stdin().lock().lines().map_while(Result::ok) {
                if proxy.send_event(format!("\0host {line}")).is_err() {
                    break;
                }
            }
        });
        self.native.emit(&format!("ready {}", self.settings.height));
    }
    pub(super) fn native_message(&mut self, line: &str) {
        if !self.native.active || !self.ready || self.owner == 0 {
            return;
        }
        let (verb, arg) = line.split_once(' ').unwrap_or((line, ""));
        match verb {
            "frame" if self.docked() => {
                let Some([x, y, w, room, height, visible, full]) = parse_frame(arg) else {
                    return;
                };
                self.apply_frame([x, y, w, room, height, visible, full]);
            }
            "height" => {
                if let Ok(h) = arg.parse::<i32>() {
                    self.settings.height = h.clamp(180, 2400);
                    self.last_save = Some(Instant::now());
                }
            }
            "request" => {
                if let Ok(request) = serde_json::from_str::<Request>(arg)
                    && request.validate()
                {
                    self.request(request);
                }
            }
            "stop" => self.send(serde_json::json!(["stop"])),
            // Turning off the host module also removes the floating
            // taskbar entry. The renderer and active jobs remain alive.
            "hide" if !self.docked() => {
                if let Some(window) = &self.window {
                    host::set_panel_visible(window, false);
                }
            }
            "toggle" if !self.docked() => {
                if self.is_open() {
                    self.hide()
                } else {
                    self.show()
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_well_formed_host_frames_can_move_the_control() {
        assert_eq!(
            parse_frame("6 40 1450 827 440 330 0"),
            Some([6, 40, 1450, 827, 440, 330, 0])
        );
        assert_eq!(parse_frame("0 0 0 0 0 0 0"), Some([0; 7]));
        for bad in [
            "1 1 1 1 1 1",
            "0 0 50 30 30 31 0",
            "1 2 3 4 -1 0 0",
            "1 1 1 1 1 1 0 extra",
            "1 2 3 1 2 2 0",
        ] {
            assert_eq!(parse_frame(bad), None);
        }
    }
}
