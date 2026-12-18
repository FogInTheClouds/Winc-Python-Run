//! Winc 0.3.601 appearance preferences. Only validated RGB values reach the UI.
//! The child works with either the official host or its bottom-panel extension.
use serde_json::Value;
use std::{
    fmt::Write as _,
    fs,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr::null,
    sync::LazyLock,
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0},
    Storage::FileSystem::{
        FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
        FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
    },
    System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects},
};
use winit::event_loop::EventLoopProxy;

pub const FILE_CHANGED: &str = "\0theme-change";

// Watch only the portable/installed Winc configuration directory and the
// local themes directory. A write wakes the UI even between normal polls.
struct ConfigWatch {
    stop: HANDLE,
    worker: Option<JoinHandle<()>>,
}
impl ConfigWatch {
    fn start(config: &Path, proxy: EventLoopProxy<String>) -> Option<Self> {
        let config = config.to_owned();
        let directory = config.parent()?.to_owned();
        let stop = unsafe { CreateEventW(null(), 1, 0, null()) };
        if stop.is_null() {
            return None;
        }
        let token = stop as usize;
        let worker = thread::Builder::new()
            .name("winc-theme".into())
            .spawn(move || {
                let mut handles = vec![token as HANDLE];
                let mut dirs = Vec::new();
                for dir in [&directory, &directory.join("themes")] {
                    let path: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
                    let handle = unsafe {
                        FindFirstChangeNotificationW(
                            path.as_ptr(),
                            0,
                            FILE_NOTIFY_CHANGE_FILE_NAME
                                | FILE_NOTIFY_CHANGE_LAST_WRITE
                                | FILE_NOTIFY_CHANGE_SIZE,
                        )
                    };
                    if handle != INVALID_HANDLE_VALUE && !handle.is_null() {
                        handles.push(handle);
                        dirs.push(dir == &directory);
                    }
                }
                let mut previous = stamp(&config);
                while handles.len() > 1 {
                    let result = unsafe {
                        WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, INFINITE)
                    };
                    let index = result.wrapping_sub(WAIT_OBJECT_0) as usize;
                    if index == 0 || index >= handles.len() {
                        break;
                    }
                    let reset = unsafe { FindNextChangeNotification(handles[index]) };
                    let current = stamp(&config);
                    // Ignore non-theme profile writes (sessions, window state).
                    if (current != previous || !dirs[index - 1])
                        && proxy.send_event(FILE_CHANGED.into()).is_err()
                    {
                        break;
                    }
                    previous = current;
                    if reset == 0 {
                        break;
                    }
                }
                for handle in handles.into_iter().skip(1) {
                    unsafe {
                        FindCloseChangeNotification(handle);
                    }
                }
            })
            .ok();
        match worker {
            Some(worker) => Some(Self {
                stop,
                worker: Some(worker),
            }),
            None => {
                unsafe {
                    CloseHandle(stop);
                }
                None
            }
        }
    }
}
impl Drop for ConfigWatch {
    fn drop(&mut self) {
        unsafe {
            SetEvent(self.stop);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        unsafe {
            CloseHandle(self.stop);
        }
    }
}

static BUILTINS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../web/palettes.json")).expect("embedded Winc palettes")
});
const ANSI: [&str; 16] = [
    "black",
    "red",
    "green",
    "yellow",
    "blue",
    "magenta",
    "cyan",
    "white",
    "brightBlack",
    "brightRed",
    "brightGreen",
    "brightYellow",
    "brightBlue",
    "brightMagenta",
    "brightCyan",
    "brightWhite",
];

#[derive(Clone, Copy, PartialEq, Debug)]
struct Rgb([u8; 3]);
const WHITE: Rgb = Rgb([255; 3]);
const BLACK: Rgb = Rgb([0; 3]);
impl Rgb {
    fn parse(s: &str, under: Self) -> Option<Self> {
        let digits = s.strip_prefix('#')?;
        if !digits.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let short;
        let s = match digits.len() {
            3 | 4 => {
                short = digits.chars().flat_map(|c| [c, c]).collect::<String>();
                short.as_str()
            }
            6 | 8 => digits,
            _ => return None,
        };
        let value = u32::from_str_radix(s, 16).ok()?;
        let [r, g, b, a] = if s.len() == 8 {
            value
        } else {
            (value << 8) | 255
        }
        .to_be_bytes();
        Some(under.mix(Self([r, g, b]), f32::from(a) / 255.0))
    }
    fn mix(self, other: Self, share: f32) -> Self {
        Self(std::array::from_fn(|i| {
            let a = f32::from(self.0[i]);
            (a + (f32::from(other.0[i]) - a) * share).round() as u8
        }))
    }
    fn luminance(self) -> f32 {
        let [r, g, b] = self.0.map(|v| {
            let s = f32::from(v) / 255.;
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        });
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }
    fn contrast(self, other: Self) -> f32 {
        let (a, b) = (self.luminance(), other.luminance());
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }
    fn readable(self, bg: Self, ratio: f32) -> Self {
        let end = if bg.contrast(BLACK) > bg.contrast(WHITE) {
            BLACK
        } else {
            WHITE
        };
        (0..20)
            .map(|i| self.mix(end, i as f32 / 20.))
            .find(|c| c.contrast(bg) >= ratio)
            .unwrap_or(end)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Palette {
    pub dark: bool,
    frame: Rgb,
    pub css: String,
    pub card: [u8; 3],
    pub accent: [u8; 3],
    pub popup: [u8; 3],
    pub text: [u8; 3],
}
fn default_id(dark: bool) -> &'static str {
    if dark { "winc-night" } else { "winc-day" }
}

// Winc 0.3.601 uses RADIUS_ISLAND = 10 for the file tree, editor and
// bottom panels. WebView2 already scales CSS pixels by the monitor DPI.
fn island_radius(config: &Value) -> f64 {
    config["ui"]["zoom"]
        .as_f64()
        .filter(|z| (70.0..=200.0).contains(z))
        .unwrap_or(100.0)
        .round()
        / 10.0
}

fn resolve(dark: bool, id: &str, custom: &Value, radius: f64) -> Palette {
    let default = &BUILTINS[default_id(dark)];
    let builtin = BUILTINS
        .get(id)
        .filter(|t| t["dark"].as_bool() == Some(dark));
    let base = custom["base"].as_str().and_then(|id| BUILTINS.get(id));
    let custom_dark = custom["dark"]
        .as_bool()
        .or_else(|| base.and_then(|b| b["dark"].as_bool()))
        .unwrap_or(false);
    let (base, over) = if let Some(t) = builtin {
        (t, &Value::Null)
    } else if custom.is_object() && custom_dark == dark {
        (base.unwrap_or(default), custom)
    } else {
        (default, &Value::Null)
    };
    let color = |path: &str| {
        let fallback = Rgb::parse(
            base["colors"].pointer(path).unwrap().as_str().unwrap(),
            BLACK,
        )
        .unwrap();
        over["colors"]
            .pointer(path)
            .and_then(Value::as_str)
            .and_then(|hex| Rgb::parse(hex, fallback))
            .unwrap_or(fallback)
    };
    let tint = over["tintedTab"]
        .as_bool()
        .or_else(|| base["tintedTab"].as_bool())
        .unwrap_or(true);
    let ink = if dark { WHITE } else { BLACK };
    let card = color("/card");
    let text = color("/text").readable(card, 4.5);
    let frame = color("/frame");
    let popup = color("/popup");
    let accent = color("/accent");
    let fill = color("/accentFill");
    let selection = color("/selection");
    let output = color("/syntax/text").readable(card, 4.5);
    let green = color("/git/added");
    let ansi = ANSI.map(|key| color(&format!("/ansi/{key}")));
    // Keep stderr softer than an error badge, including SGR 31 and mixed streams.
    let base_red = if over["colors"]["ansi"]["red"].is_null() && over["colors"]["error"].is_string()
    {
        color("/error")
    } else {
        ansi[1]
    };
    let red = base_red
        .mix(ink, if dark { 0.28 } else { 0.09 })
        .readable(card, 4.5);
    let (tab, weight) = match (tint, dark) {
        (true, true) => (fill, 0.24),
        (true, false) => (fill, 0.10),
        (false, true) => (ink, 0.085),
        (false, false) => (ink, 0.04),
    };
    let active_tab = card.mix(tab, weight);
    // Match Winc's Python file glyph and the theme's blue filename tint.
    let python = if dark {
        Rgb([0x6c, 0xa6, 0xe0])
    } else {
        Rgb([0x2f, 0x6f, 0xb0])
    };
    let selected = card.mix(fill, if dark { 0.32 } else { 0.16 });
    let menu = popup.mix(fill, if dark { 0.32 } else { 0.16 });
    let hit = card.mix(green, if dark { 0.34 } else { 0.24 });
    let here = card.mix(green, if dark { 0.62 } else { 0.46 });
    let mut css = format!(
        ":root{{color-scheme:{};--shadow:{};--island-radius:{radius}px;--winc-zoom:{};",
        if dark { "dark" } else { "light" },
        if dark { "#0006" } else { "#0002" },
        radius / 10.
    );
    let mut add = |name: &str, Rgb([r, g, b]): Rgb| {
        write!(css, "--{name}:#{r:02x}{g:02x}{b:02x};").unwrap();
    };
    for (name, c) in [
        ("bg", card),
        ("bar", card),
        ("frame", frame),
        ("popup", popup),
        ("popup-text", text.readable(popup, 4.5)),
        ("popup-dim", color("/textMuted").readable(popup, 3.5)),
        ("txt", text),
        ("output", output),
        ("dim", color("/textMuted").readable(card, 3.5)),
        ("faint", color("/textDim").readable(card, 3.0)),
        ("blue", fill),
        ("accent", accent),
        ("link", accent.readable(card, 4.5)),
        ("on-accent", WHITE.readable(fill, 4.5)),
        ("selection", selection),
        ("selection-text", output.readable(selection, 4.5)),
        ("caret", if dark { text.mix(WHITE, 0.4) } else { BLACK }),
        ("stderr", red),
        ("danger", color("/error").readable(card, 3.0)),
        ("warning", color("/warning").readable(card, 4.5)),
        ("input", ansi[2].readable(card, 4.5)),
        ("green", green.readable(card, 3.0)),
        ("line", card.mix(ink, if dark { 0.07 } else { 0.09 })),
        ("edge", card.mix(ink, 0.19)),
        ("popup-edge", popup.mix(ink, 0.13)),
        ("hover", card.mix(ink, if dark { 0.075 } else { 0.055 })),
        ("pressed", card.mix(ink, 0.14)),
        ("tab", active_tab),
        ("tab-text", color("/git/modified").readable(active_tab, 4.5)),
        ("python", python.readable(active_tab, 3.0)),
        ("selected", selected),
        ("selected-text", text.readable(selected, 4.5)),
        ("menu-focus", menu),
        ("menu-text", text.readable(menu, 4.5)),
        ("current", card.mix(accent, if dark { 0.14 } else { 0.10 })),
        ("hit", hit),
        ("hit-text", output.readable(hit, 4.5)),
        ("hit-here", here),
        ("hit-here-text", text.readable(here, 4.5)),
        ("thumb", card.mix(ink, 0.26)),
        ("thumb-hover", card.mix(ink, 0.40)),
    ] {
        add(name, c)
    }
    for (i, c) in ansi.into_iter().enumerate() {
        add(
            &format!("ansi-{i}"),
            if i == 1 { red } else { c.readable(card, 3.0) },
        );
    }
    css.push('}');
    Palette {
        dark,
        frame,
        css,
        card: card.0,
        accent: fill.0,
        popup: popup.0,
        text: text.0,
    }
}

// Winc accepts JSONC. Skip comments and trailing commas outside strings only.
fn jsonc(bytes: &[u8]) -> Option<Value> {
    let bytes = bytes.strip_prefix(&[239, 187, 191]).unwrap_or(bytes);
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut quoted = false;
    let mut comma = None;
    while i < bytes.len() {
        let b = bytes[i];
        i += 1;
        if quoted {
            out.push(b);
            if b == b'\\' {
                out.push(*bytes.get(i)?);
                i += 1
            } else if b == b'"' {
                quoted = false
            }
            continue;
        }
        match (b, bytes.get(i)) {
            (b'/', Some(b'/')) => {
                while i < bytes.len() && !matches!(bytes[i], b'\r' | b'\n') {
                    i += 1
                }
                out.push(b' ');
                continue;
            }
            (b'/', Some(b'*')) => {
                i += 1;
                i += bytes[i..].windows(2).position(|s| s == b"*/")? + 2;
                out.push(b' ');
                continue;
            }
            (b'"', _) => {
                quoted = true;
                comma = None;
            }
            (b',', _) => comma = Some(out.len()),
            (b'}' | b']', _) => {
                if let Some(k) = comma.take() {
                    out[k] = b' '
                }
            }
            _ if !b.is_ascii_whitespace() => comma = None,
            _ => {}
        }
        out.push(b)
    }
    serde_json::from_slice::<Value>(&out)
        .ok()
        .filter(Value::is_object)
}

fn theme_path(config: &Path, id: &str) -> Option<PathBuf> {
    let dir = config.parent()?;
    let valid =
        |s: &str| !s.is_empty() && !s.ends_with(['.', ' ']) && !s.contains(['\\', '/', ':', '\0']);
    if let Some(file) = id.strip_prefix("plugin:") {
        let (plugin, relative) = file.split_once('/')?;
        if valid(plugin) && relative.split('/').all(valid) && relative.ends_with(".json") {
            return Some(dir.join("plugins").join(plugin).join(relative));
        }
    } else if valid(id) && BUILTINS.get(id).is_none() {
        return Some(dir.join("themes").join(format!("{id}.json")));
    }
    None
}
type Stamp = Option<(SystemTime, u64)>;
fn stamp(file: &Path) -> Stamp {
    let meta = fs::metadata(file).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}
pub(crate) fn read(file: &Path) -> Option<Value> {
    use std::io::Read;
    let mut data = Vec::new();
    fs::File::open(file)
        .ok()?
        .take(2_097_153)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() > 2_097_152 {
        return None;
    }
    jsonc(&data)
}

// Read the solid, empty upper frame border. Winc can repaint before saving
// its appearance preferences. Only an exact palette match is actionable.
fn owner_frame(owner: isize, probe: &mut Option<crate::badge::Surface>) -> Option<Rgb> {
    let [_, _, width, _] = crate::host::host_rect(owner)?;
    if width < 90 {
        return None;
    }
    if probe.is_none() {
        *probe = crate::badge::Surface::new(8, 1);
    }
    let strip = probe.as_mut()?;
    if !strip.capture(owner as _, 64, 2) {
        return None;
    }
    let pixels = strip.pixels();
    let rgb = pixels[0] & 0xffffff;
    let [_, r, g, b] = rgb.to_be_bytes();
    pixels
        .iter()
        .all(|p| p & 0xffffff == rgb)
        .then_some(Rgb([r, g, b]))
}

struct Choice {
    source: Option<(PathBuf, Stamp)>,
    palette: Palette,
}

fn builtin_at_frame(frame: Rgb, radius: f64) -> Option<Palette> {
    let mut matches = BUILTINS.as_object()?.iter().filter(|(_, theme)| {
        theme["colors"]["frame"]
            .as_str()
            .and_then(|c| Rgb::parse(c, BLACK))
            == Some(frame)
    });
    let (id, theme) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(resolve(theme["dark"].as_bool()?, id, &Value::Null, radius))
}
impl Choice {
    fn load(path: Option<&Path>, config: &Value, dark: bool, previous: Option<&Self>) -> Self {
        let id = config[if dark { "darkTheme" } else { "lightTheme" }]
            .as_str()
            .unwrap_or(default_id(dark));
        let source = path.and_then(|p| theme_path(p, id)).map(|file| {
            let meta = stamp(&file);
            (file, meta)
        });
        let radius = island_radius(config);
        let palette = match &source {
            Some((file, Some(_))) => match read(file) {
                Some(custom) => resolve(dark, id, &custom, radius),
                None => previous
                    .filter(|c| c.source.as_ref().is_some_and(|(p, _)| p == file))
                    .map(|c| c.palette.clone())
                    .unwrap_or_else(|| resolve(dark, id, &Value::Null, radius)),
            },
            _ => resolve(dark, id, &Value::Null, radius),
        };
        Self { source, palette }
    }
    fn changed(&self) -> bool {
        self.source
            .as_ref()
            .is_some_and(|(p, old)| stamp(p) != *old)
    }
}

#[derive(Default)]
pub struct Watcher {
    check: Option<Instant>,
    burst: Option<Instant>,
    probe: Option<crate::badge::Surface>,
    notification: Option<ConfigWatch>,
    config: Stamp,
    choices: [Option<Choice>; 2],
    current: Option<Palette>,
    configured: Option<Palette>,
    awaiting_frame: bool,
    forced: Option<bool>,
    radius: f64,
    last_system: Option<bool>,
}
impl Watcher {
    pub fn current(&self) -> Option<&Palette> {
        self.current.as_ref()
    }
    pub fn poll(
        &mut self,
        path: Option<&Path>,
        owner: isize,
        system: Option<winit::window::Theme>,
        fast: bool,
    ) -> Option<&Palette> {
        let now = Instant::now();
        let interval = Duration::from_millis(if fast || self.fast() { 4 } else { 12 });
        if self
            .check
            .is_some_and(|t| now.saturating_duration_since(t) < interval)
        {
            return None;
        }
        // Match the host on the next visible UI tick, without decoding
        // configuration or rebuilding CSS when nothing changed.
        let invalidated = self.check.is_none();
        self.check = Some(now);
        let dark = match std::env::var("WINC_THEME").as_deref() {
            Ok("dark") => true,
            Ok("light") => false,
            _ => system != Some(winit::window::Theme::Light),
        };
        let observed = owner_frame(owner, &mut self.probe);
        // The native frame is already visible. Use a cached palette before
        // doing filesystem I/O when the new frame identifies it uniquely.
        // The following poll still reconciles the committed configuration.
        if !invalidated
            && !self.awaiting_frame
            && let Some(color) = observed
            && self.current.as_ref().is_some_and(|p| p.frame != color)
        {
            let mut matching = self
                .choices
                .iter()
                .flatten()
                .filter(|c| c.palette.frame == color);
            let cached = matching.next();
            let palette = match (cached, matching.next()) {
                (Some(c), None) => Some(c.palette.clone()),
                (None, _) => builtin_at_frame(color, self.radius),
                _ => None,
            };
            if let Some(palette) = palette {
                self.current = Some(palette);
                self.burst = Some(now);
                return self.current.as_ref();
            }
        }
        self.update(path, dark, || observed)
    }
    pub fn watch(&mut self, path: Option<&Path>, proxy: EventLoopProxy<String>) {
        self.notification = path.and_then(|p| ConfigWatch::start(p, proxy));
    }
    pub fn invalidate(&mut self) {
        self.check = None;
        self.burst = Some(Instant::now());
    }
    pub fn fast(&self) -> bool {
        self.burst
            .is_some_and(|t| t.elapsed() < Duration::from_millis(350))
    }
    fn update(
        &mut self,
        path: Option<&Path>,
        system_dark: bool,
        frame: impl FnOnce() -> Option<Rgb>,
    ) -> Option<&Palette> {
        let meta = path.and_then(stamp);
        let reload = self.current.is_none()
            || meta != self.config
            || self.choices.iter().flatten().any(Choice::changed);
        if reload {
            // An atomic file replacement can momentarily hide config.json.
            // Retain the previous palette until the completed write is read.
            if path.is_some() && meta.is_none() && self.current.is_some() {
                return None;
            }
            let config = match (path, meta) {
                (Some(p), Some(_)) => match read(p) {
                    Some(config) => config,
                    None if self.current.is_some() => return None,
                    None => Value::Null,
                },
                _ => Value::Null,
            };
            self.forced = match config["theme"].as_str() {
                Some("dark") => Some(true),
                Some("light") => Some(false),
                _ => None,
            };
            self.radius = island_radius(&config);
            // Prepare both configured palettes even in forced dark/light
            // mode, so the next painted frame can select either instantly.
            self.choices = std::array::from_fn(|i| {
                Some(Choice::load(
                    path,
                    &config,
                    i == 1,
                    self.choices[i].as_ref(),
                ))
            });
            self.config = meta;
        }
        let system_changed = self.last_system != Some(system_dark);
        self.last_system = Some(system_dark);
        let dark = self.forced.unwrap_or_else(|| {
            if system_changed {
                system_dark
            } else {
                self.current.as_ref().map_or(system_dark, |p| p.dark)
            }
        });
        let preferred = &self.choices[usize::from(dark)].as_ref()?.palette;
        let other = &self.choices[usize::from(!dark)].as_ref()?.palette;
        let observed = frame();
        // The native panel presents synchronously. Prepare the preference
        // immediately, but wait for the host's new frame when its old frame
        // is still visible. This avoids switching a full refresh too early.
        // If the host is hidden or both themes share a frame color, use the
        // committed preference directly.
        if reload || system_changed || self.configured.is_none() {
            let configured = preferred;
            let changed = self
                .configured
                .as_ref()
                .is_some_and(|old| old != configured);
            self.configured = Some(configured.clone());
            if changed {
                self.awaiting_frame = false;
                if self.current.as_ref() != Some(configured) {
                    self.burst = Some(Instant::now());
                    if observed.is_some()
                        && observed == self.current.as_ref().map(|p| p.frame)
                        && observed != Some(configured.frame)
                    {
                        self.awaiting_frame = true;
                        return None;
                    }
                    self.current = Some(configured.clone());
                    return self.current.as_ref();
                }
            }
        }
        if self.awaiting_frame {
            let configured = self.configured.as_ref()?;
            if observed.is_none() || observed == Some(configured.frame) {
                self.current = Some(configured.clone());
                self.awaiting_frame = false;
                self.burst = Some(Instant::now());
                return self.current.as_ref();
            }
            if observed == self.current.as_ref().map(|p| p.frame) {
                return None;
            }
            // A different theme preview may arrive before its configuration
            // write. Keep frame matching authoritative in that case.
            self.awaiting_frame = false;
        }
        let detected_builtin;
        let selected = match observed {
            Some(color) if color == preferred.frame => preferred,
            Some(color) if color == other.frame => other,
            Some(color) if !reload && self.current.as_ref().is_some_and(|p| p.frame == color) => {
                self.current.as_ref()?
            }
            Some(color) => {
                // Selecting a different bundled theme may repaint before
                // the config write. Only match unique, exact frame colors.
                detected_builtin = builtin_at_frame(color, self.radius);
                detected_builtin.as_ref().unwrap_or_else(|| {
                    if !reload && !system_changed {
                        self.current.as_ref().unwrap_or(preferred)
                    } else {
                        preferred
                    }
                })
            }
            None => self.current.as_ref().unwrap_or(preferred),
        };
        if self.current.as_ref() == Some(selected) {
            return None;
        }
        self.current = Some(selected.clone());
        self.burst = Some(Instant::now());
        self.current.as_ref()
    }
    #[cfg(test)]
    fn refresh(&mut self, path: Option<&Path>, system_dark: bool) -> Option<&Palette> {
        self.update(path, system_dark, || None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn resolve(dark: bool, id: &str, custom: &Value) -> Palette {
        super::resolve(dark, id, custom, 10.0)
    }

    #[test]
    fn panel_radius_tracks_winc_zoom_without_changing_colors() {
        for (zoom, expected) in [
            (70., 7.),
            (100., 10.),
            (125., 12.5),
            (149.6, 15.),
            (200., 20.),
            (201., 10.),
            (0., 10.),
        ] {
            let config = json!({"ui":{"zoom":zoom}});
            let choice = Choice::load(None, &config, true, None);
            assert!(
                choice
                    .palette
                    .css
                    .contains(&format!("--island-radius:{expected}px;"))
            );
            assert!(
                choice
                    .palette
                    .css
                    .contains(&format!("--winc-zoom:{};", expected / 10.))
            );
            assert_eq!(
                choice.palette.card,
                resolve(true, "winc-night", &Value::Null).card
            );
        }
        assert_eq!(island_radius(&Value::Null), 10.);
    }

    fn token(p: &Palette, key: &str) -> Rgb {
        let (_, value) = p.css.split_once(&format!("--{key}:")).unwrap();
        Rgb::parse(value.split(';').next().unwrap(), BLACK).unwrap()
    }

    #[test]
    fn winc_python_mark_and_filename_use_the_host_theme() {
        let ink = resolve(true, "ink", &Value::Null);
        assert_eq!(token(&ink, "python"), Rgb([0x6c, 0xa6, 0xe0]));
        assert_eq!(token(&ink, "tab-text"), Rgb([0x6c, 0x9f, 0xe8]));
        assert_eq!(token(&ink, "tab"), Rgb([0x1f, 0x30, 0x50]));
        let day = resolve(false, "winc-day", &Value::Null);
        assert_eq!(token(&day, "python"), Rgb([0x2f, 0x6f, 0xb0]));
    }

    #[test]
    fn all_winc_palettes_match_their_cards_and_are_readable() {
        let themes = BUILTINS.as_object().unwrap();
        assert_eq!(themes.len(), 16);
        assert_eq!(themes.values().filter(|t| t["dark"] == true).count(), 8);
        for (id, t) in themes {
            let dark = t["dark"].as_bool().unwrap();
            let p = resolve(dark, id, &Value::Null);
            assert_eq!(p.dark, dark);
            let card = Rgb::parse(t["colors"]["card"].as_str().unwrap(), BLACK).unwrap();
            assert_eq!(p.card, card.0);
            assert_eq!(token(&p, "ansi-1"), token(&p, "stderr"));
            assert!(token(&p, "python").contrast(token(&p, "tab")) >= 3.0, "{id}");
            for key in ["output", "txt", "stderr", "link", "input"] {
                assert!(token(&p, key).contrast(card) >= 4.5, "{id}: {key}");
            }
            for key in ["selection", "hit", "hit-here", "tab", "selected", "popup"] {
                assert!(
                    token(&p, key).contrast(token(&p, &format!("{key}-text"))) >= 4.5,
                    "{id}: {key}"
                );
            }
            for i in 0..16 {
                assert!(token(&p, &format!("ansi-{i}")).contrast(card) >= 3.0);
            }
            assert_eq!(
                resolve(!dark, id, &Value::Null),
                resolve(!dark, default_id(!dark), &Value::Null)
            );
        }
    }

    #[test]
    fn jsonc_inheritance_and_color_validation() {
        let data = br##"{ // theme
          "name": "url://x /*keep*/ \"quoted\"",
          "base":"winc-night", "colors":{
          "frame":"#112233", "card":"#123", "accentFill":"#abc",
          "text":"#fff;}</style>", "syntax":{"text":"#def",}, /* allow trailing comma */
          },}"##;
        let t = jsonc(data).unwrap();
        assert_eq!(t["name"], "url://x /*keep*/ \"quoted\"");
        let p = resolve(true, "dev", &t);
        assert_eq!(p.card, [17, 34, 51]);
        assert_eq!(p.accent, [170, 187, 204]);
        assert!(!p.css.contains('<'));
        assert_eq!(token(&p, "output"), Rgb([221, 238, 255]));
        assert_eq!(p.popup, resolve(true, "winc-night", &Value::Null).popup);
        assert_eq!(Rgb::parse("#fff0", BLACK), Some(BLACK));
        assert_eq!(Rgb::parse("#ffffff80", BLACK), Some(Rgb([128; 3])));
        assert!(jsonc(b"{/* broken").is_none());
        assert!(Rgb::parse("#12345", BLACK).is_none());
        assert!(Rgb::parse("#aabbcc; color:red", BLACK).is_none());
    }

    #[test]
    fn theme_paths_are_scoped_to_the_profile() {
        let cfg = Path::new("data/config.json");
        assert_eq!(
            theme_path(cfg, "mine").unwrap(),
            Path::new("data/themes/mine.json")
        );
        assert_eq!(
            theme_path(cfg, "plugin:my.theme/themes/abc.json").unwrap(),
            Path::new("data/plugins/my.theme/themes/abc.json")
        );
        for id in [
            "sky",
            "../outside",
            "C:/outside",
            "plugin:a/../x.json",
            "plugin:a/z.exe",
            "plugin:../abc.json",
            "plugin:a/dir\\x.json",
        ] {
            assert!(theme_path(cfg, id).is_none(), "{id}");
        }
    }

    #[test]
    fn auto_uses_wincs_displayed_appearance_even_when_windows_disagrees() {
        let mut watcher = Watcher::default();
        let dark = resolve(true, "winc-night", &Value::Null);
        let light = resolve(false, "winc-day", &Value::Null);
        assert_eq!(
            watcher.update(None, false, || Some(dark.frame)).unwrap(),
            &dark
        );
        assert!(watcher.update(None, false, || None).is_none());
        assert_eq!(
            watcher.update(None, false, || Some(light.frame)).unwrap(),
            &light
        );
    }
    #[test]
    fn forced_mode_and_builtin_preview_follow_painted_frame_before_config_write() {
        let dir = std::env::temp_dir().join(format!("winc-theme-paint-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.json");
        fs::write(
            &config,
            r#"{"theme":"dark","darkTheme":"winc-night","lightTheme":"sky"}"#,
        )
        .unwrap();
        let mut w = Watcher::default();
        let path = Some(config.as_path());
        let dark = resolve(true, "winc-night", &Value::Null);
        let light = resolve(false, "sky", &Value::Null);
        let other = resolve(false, "paper", &Value::Null);
        assert_eq!(w.update(path, true, || Some(dark.frame)).unwrap(), &dark);
        assert_eq!(w.update(path, true, || Some(light.frame)).unwrap(), &light);
        assert!(w.update(path, true, || Some(light.frame)).is_none());
        assert_eq!(w.update(path, true, || Some(other.frame)).unwrap(), &other);
        fs::write(
            &config,
            r#"{"theme":"light","lightTheme":"paper","darkTheme":"winc-night"}"#,
        )
        .unwrap();
        assert!(w.update(path, true, || Some(other.frame)).is_none());
        assert_eq!(w.update(path, true, || Some(dark.frame)).unwrap(), &dark);
        fs::remove_file(&config).unwrap();
        fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn committed_appearance_waits_for_native_host_paint() {
        let dir = std::env::temp_dir().join(format!("winc-theme-commit-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.json");
        let path = Some(config.as_path());
        let mut w = Watcher::default();
        let dark = resolve(true, "winc-night", &Value::Null);
        let light = resolve(false, "sky", &Value::Null);
        fs::write(&config, r#"{"theme":"dark","lightTheme":"sky"}"#).unwrap();
        assert_eq!(w.update(path, true, || Some(dark.frame)).unwrap(), &dark);
        fs::write(&config, r#"{"theme":"light","lightTheme":"sky"}"#).unwrap();
        assert!(w.update(path, true, || Some(dark.frame)).is_none());
        assert!(w.update(path, true, || Some(dark.frame)).is_none());
        assert_eq!(w.current(), Some(&dark));
        assert_eq!(w.update(path, true, || Some(light.frame)).unwrap(), &light);
        assert!(!w.awaiting_frame);
        assert_eq!(w.update(path, true, || Some(dark.frame)).unwrap(), &dark);
        fs::remove_file(config).unwrap();
        fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn live_auto_theme_and_incomplete_writes_keep_existing_state() {
        let dir = std::env::temp_dir().join(format!(
            "winc-theme-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("themes")).unwrap();
        let config = dir.join("config.json");
        let file = dir.join("themes/test.json");
        let mut w = Watcher::default();
        let path = Some(config.as_path());
        fs::write(
            &config,
            json!({"theme":"auto","lightTheme":"sky","darkTheme":"test"}).to_string(),
        )
        .unwrap();
        fs::write(&file, r##"{"dark":true,"colors":{"card":"#123"}}"##).unwrap();
        assert_eq!(
            w.refresh(path, false).unwrap(),
            &resolve(false, "sky", &Value::Null)
        );
        assert_eq!(w.refresh(path, true).unwrap().card, [17, 34, 51]);
        assert!(w.refresh(path, true).is_none());
        fs::write(&file, "{").unwrap();
        assert!(w.refresh(path, true).is_none());
        assert_eq!(w.current().unwrap().card, [17, 34, 51]);
        fs::write(&file, r##"{"dark":true,"colors":{"card":"#26282c"}}"##).unwrap();
        assert_eq!(w.refresh(path, true).unwrap().card, [38, 40, 44]);
        fs::write(&config, "{/*").unwrap();
        assert!(w.refresh(path, false).is_none());
        assert!(w.current().unwrap().dark);
        fs::write(&config, r#"{"theme":"light"}"#).unwrap();
        assert!(!w.refresh(path, true).unwrap().dark);
        fs::remove_file(&config).unwrap();
        fs::remove_file(&file).unwrap();
        fs::remove_dir(dir.join("themes")).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
