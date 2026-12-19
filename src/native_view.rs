//! Rust-owned Run panel. The existing launcher and task controller receive
//! the same typed requests from a native Win32 child and standard edit controls.
use crate::{
    console::{self, Buffer, Ink, Match, Position, SearchFlags},
    paint::{self, Canvas, Color, Colors, Rect, Renderer},
    settings::{DEFAULT_CONSOLE_SIZE, History, Python, Request},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::{BTreeSet, VecDeque},
    mem::size_of,
    path::PathBuf,
    ptr::{null, null_mut},
    sync::{Arc, Weak, mpsc},
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;
use windows::Win32::Graphics::DirectWrite::IDWriteTextLayout;
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::*, HiDpi::GetDpiForWindow, Input::KeyboardAndMouse::*, WindowsAndMessaging::*,
        },
    },
    w,
};
use winit::event_loop::EventLoopProxy;

const SEARCH_READY: u32 = WM_APP + 17;
const EDIT_KEY: u32 = WM_APP + 18;
const DISMISS_MENU: u32 = WM_APP + 19;
const TIMER: usize = 1;
const QUERY: usize = 1;
const INPUT: usize = 2;
const LOOKUP: usize = 3;
// The native Unicode EDIT limit is measured in UTF-16 code units.
const EDIT_LIMIT: usize = 1_000_000;
const QUERY_TOO_LONG: &str = "搜索内容过长，请缩短后重试。";
const TOOL_SIZE: f32 = 22.;
const TOOL_STEP: f32 = 26.;
const RAIL_WIDTH: f32 = 38.;
// The separator bisects the gap between the first two button rows.
const ACTION_HEIGHT: f32 = 6. + (TOOL_SIZE + TOOL_STEP) / 2.;
// Winc rounds after applying the user zoom and display scale.
fn console_line_height(size: f32) -> f32 {
    (size * (20. / 13.)).round().max(8.)
}
fn console_caret(x: f32, y: f32, height: f32, scale: f32) -> Rect {
    let inset = (2. * scale).round().max(1.);
    Rect::new(x.round(), y + inset, inset, (height - 2. * inset).max(1.))
}
fn tool_rect(left: f32, top: f32, scale: f32, col: usize, row: usize) -> Rect {
    Rect::new(
        left + ((RAIL_WIDTH - TOOL_SIZE) / 2. + col as f32 * TOOL_STEP) * scale,
        top + (6. + row as f32 * TOOL_STEP) * scale,
        TOOL_SIZE * scale,
        TOOL_SIZE * scale,
    )
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn mouse(l: LPARAM) -> (f32, f32) {
    ((l as u16 as i16) as f32, ((l >> 16) as u16 as i16) as f32)
}
fn down(key: u16) -> bool {
    unsafe { GetKeyState(key as i32) < 0 }
}
fn search_toggle(key: u16) -> Option<&'static str> {
    match u8::try_from(key).ok()? {
        b'C' => Some("case"),
        b'W' => Some("word"),
        b'X' => Some("regex"),
        _ => None,
    }
}
fn search_syschar(ch: WPARAM) -> bool {
    u8::try_from(ch).is_ok_and(|c| search_toggle(c.to_ascii_uppercase() as u16).is_some())
}
fn title(r: &Request) -> String {
    r.file
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}
// Keep .py/.pyw visible even when the stem contains wide or combined glyphs.
fn compact_tab<T>(name: &str, fit: impl Fn(&str) -> Option<T>) -> Option<T> {
    if let Some((stem, ext)) = name.rsplit_once('.') {
        compact_label(stem, |label| fit(&format!("{label}.{ext}")))
            .or_else(|| fit(&format!(".{ext}")))
            .or_else(|| fit("…"))
    } else {
        compact_label(name, fit)
    }
}
fn history_time(ms: u64) -> String {
    use windows_sys::Win32::UI::Shell::{FDTF_SHORTDATE, FDTF_SHORTTIME, SHFormatDateTimeW};
    let ticks = ms.saturating_add(11_644_473_600_000).saturating_mul(10_000);
    let utc = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut flags = FDTF_SHORTDATE | FDTF_SHORTTIME;
    let mut buf = [0u16; 128];
    if unsafe { SHFormatDateTimeW(&utc, &mut flags, buf.as_mut_ptr(), buf.len() as u32) } <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..buf.iter().position(|v| *v == 0).unwrap_or(buf.len())])
}
fn python_label(p: &Python) -> String {
    let Some(v) = &p.version else {
        return p.name.clone();
    };
    let short = v.split('.').take(2).collect::<Vec<_>>().join(".");
    let name = p.name.trim();
    static PREFIX: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^python[ _-]?\d+(?:\.\d+)?(?:[ _-]+|$)").unwrap()
    });
    let suffix = PREFIX.replace(name, "");
    if suffix.is_empty() {
        format!("Python {short}")
    } else {
        format!("Python {short} ({suffix})")
    }
}

/// Measure the actual font. Keep both ends of long paths and never split
/// combined glyphs. Short notifications need only one DirectWrite layout.
fn notification_layout(
    text: &str,
    width: f32,
    layout: impl Fn(&str) -> Option<IDWriteTextLayout>,
) -> Option<IDWriteTextLayout> {
    let full = layout(text)?;
    if paint::text_width(&full) <= width {
        return Some(full);
    }
    compact_label(text, |label| {
        let candidate = layout(label)?;
        (paint::text_width(&candidate) <= width).then_some(candidate)
    })
}

fn compact_label<T>(text: &str, fit: impl Fn(&str) -> Option<T>) -> Option<T> {
    let mut offsets: Vec<_> = text.grapheme_indices(true).map(|(i, _)| i).collect();
    let mut high = offsets.len();
    offsets.push(text.len());
    let mut low = 0;
    let mut best = fit("…")?;
    while low + 1 < high {
        let keep = (low + high) / 2;
        let prefix = &text[..offsets[keep.div_ceil(2)]];
        let suffix = &text[offsets[offsets.len() - 1 - keep / 2]..];
        if let Some(candidate) = fit(&format!("{prefix}…{suffix}")) {
            low = keep;
            best = candidate;
        } else {
            high = keep;
        }
    }
    Some(best)
}

// Unlike the console, a tooltip can wrap. Keep these settings on its own
// layout so cached DirectWrite formats still work for single-line labels.
fn tooltip_layout(
    text: &str,
    frame: Rect,
    anchor: Rect,
    mouse_x: f32,
    scale: f32,
    obstacles: &[Rect],
    layout: impl Fn(&str, f32, f32) -> Option<IDWriteTextLayout>,
) -> Option<(Rect, IDWriteTextLayout)> {
    use windows::Win32::Graphics::DirectWrite::{
        DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_EMERGENCY_BREAK,
    };
    let gap = 5. * scale;
    let bounds = frame.inset(gap);
    let width = (bounds.w - 16. * scale).floor();
    let height = (bounds.h - 8. * scale).floor();
    if width < 1. || height < 1. {
        return None;
    }
    let fit = |label: &str, limit: f32| {
        let lines = layout(label, limit, height)?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        unsafe {
            lines.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR).ok()?;
            lines.SetWordWrapping(DWRITE_WORD_WRAPPING_EMERGENCY_BREAK).ok()?;
            lines.GetMetrics(&mut metrics).ok()?;
        }
        let w = metrics.width.ceil() + 16. * scale;
        let h = metrics.height.ceil() + 8. * scale;
        if w > bounds.w || h > bounds.h {
            return None;
        }
        let x = (mouse_x + 12. * scale).min(bounds.right() - w).max(bounds.x);
        // Native edit controls and Winc's caption buttons paint above Run.
        let candidates = [x, bounds.x, bounds.right() - w].into_iter().flat_map(|x| {
            [anchor.bottom() + gap, anchor.y - gap - h]
                .into_iter()
                .chain(obstacles.iter().flat_map(|r| [r.bottom() + gap, r.y - gap - h]))
                .chain([bounds.bottom() - h, bounds.y])
                .map(move |y| Rect::new(x, y, w, h))
        });
        let rect = candidates.filter(|r| {
            r.y >= bounds.y && r.bottom() <= bounds.bottom()
                && !obstacles.iter().any(|o| o.w > 0. && o.h > 0. && intersect(*r, *o))
        }).min_by_key(|r| intersect(*r, anchor))?;
        Some((rect, lines))
    };
    let preferred = width.min(344. * scale);
    fit(text, preferred)
        .or_else(|| if preferred < width { fit(text, width) } else { None })
        .or_else(|| compact_label(text, |label| fit(label, width)))
}

fn edit_bounds(r: Rect) -> Rect {
    // Use the exact integer rectangle passed to SetWindowPos in Edits::place.
    Rect::new(r.x.round(), r.y.round(), r.w.round(), r.h.round())
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskState {
    Idle,
    Starting,
    Busy,
    Stopping,
    Done,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AfterExit {
    Keep,
    Restart,
    Close,
}
struct Tab {
    req: Request,
    choices: Vec<Python>,
    py: Option<PathBuf>,
    id: u64,
    state: TaskState,
    code: Option<i32>,
    buffer: Buffer,
    paused: Option<Buffer>,
    pinned: bool,
    after_exit: AfterExit,
    eof: bool,
    follow: bool,
    top: usize,
    left: f32,
    caret: Option<Position>,
    selection: Option<(Position, Position)>,
    draft: String,
    editing: bool,
    highlight: Option<usize>,
}
impl Tab {
    fn new(req: Request, choices: Vec<Python>, py: Option<PathBuf>, id: u64) -> Self {
        Self {
            req,
            choices,
            py,
            id,
            state: TaskState::Idle,
            code: None,
            buffer: Buffer::default(),
            paused: None,
            pinned: false,
            after_exit: AfterExit::Keep,
            eof: false,
            follow: true,
            top: 0,
            left: 0.,
            caret: None,
            selection: None,
            draft: String::new(),
            editing: false,
            highlight: None,
        }
    }
    fn running(&self) -> bool {
        matches!(
            self.state,
            TaskState::Starting | TaskState::Busy | TaskState::Stopping
        )
    }
    fn can_type(&self) -> bool {
        self.running() && self.state != TaskState::Stopping && !self.eof
    }
    fn request_stop(&mut self, next: AfterExit, force: bool) -> Option<&'static str> {
        if !self.running() || self.after_exit == AfterExit::Close {
            return None;
        }
        let kill = force || self.state == TaskState::Stopping;
        self.after_exit = next;
        self.state = TaskState::Stopping;
        Some(if kill { "kill" } else { "stop" })
    }
    fn output(&self) -> &Buffer {
        &self.buffer
    }
    fn live(&mut self) -> &mut Buffer {
        self.paused.as_mut().unwrap_or(&mut self.buffer)
    }
    fn selected(&self) -> Option<(Position, Position)> {
        self.selection
            .filter(|(a, b)| a != b)
            .map(|(a, b)| (a.min(b), a.max(b)))
    }
    fn write(&mut self, s: &str, ink: Ink, ansi: bool, limit: usize) {
        let base = self.buffer.base;
        self.live().write(s, ink, ansi, limit);
        if self.paused.is_none() {
            self.after_trim(base);
        }
    }
    fn after_trim(&mut self, old: usize) {
        self.top = self
            .top
            .saturating_sub(self.buffer.base.saturating_sub(old));
        self.caret = self.caret.and_then(|p| valid_position(&self.buffer, p));
        self.selection = self.selection.and_then(|(a, b)| {
            Some((
                valid_position(&self.buffer, a)?,
                valid_position(&self.buffer, b)?,
            ))
        });
        if self.highlight.is_some_and(|r| r < self.buffer.base) {
            self.highlight = None;
        }
    }
}
fn valid_position(buffer: &Buffer, mut p: Position) -> Option<Position> {
    let line = buffer.row(p.row)?;
    p.byte = p.byte.min(line.text.len());
    while !line.text.is_char_boundary(p.byte) {
        p.byte -= 1;
    }
    Some(p)
}

// A progress update can replace a row between WM_PAINT and the mouse message.
// Arc::make_mut also invalidates weak references when appending or erasing.
fn same_line(old: &Weak<console::Line>, line: &Arc<console::Line>) -> bool {
    old.as_ptr() == Arc::as_ptr(line)
}
fn frame_text<'a>(
    buffer: &'a Buffer,
    row: usize,
    source: &Weak<console::Line>,
    bytes: std::ops::Range<usize>,
) -> Option<&'a str> {
    let line = buffer.shared_row(row)?;
    if !same_line(source, line) {
        return None;
    }
    line.text.get(bytes)
}
#[derive(Deserialize)]
#[serde(default)]
struct Prefs {
    dock: bool,
    owner: bool,
    expand: bool,
    wrap: bool,
    limit: usize,
    size: u32,
    history: Vec<History>,
}
impl Default for Prefs {
    fn default() -> Self {
        Self {
            dock: true,
            owner: true,
            expand: false,
            wrap: false,
            limit: 100_000,
            size: u32::from(DEFAULT_CONSOLE_SIZE),
            history: Vec::new(),
        }
    }
}
#[derive(Clone, Copy, PartialEq, Default)]
struct Clip {
    inset: i32,
    width: i32,
    right: i32,
    header: i32,
    bottom: i32,
}
#[derive(Clone, Debug, PartialEq)]
enum Action {
    Command(&'static str),
    Tab(u64),
    Close(u64),
    Pick(PathBuf),
    History(usize),
    Confirm(u64),
    Limit(u64),
    Link(String, u32),
    Scroll,
    Horizontal,
}
#[derive(Clone)]
struct Hit {
    rect: Rect,
    action: Action,
    tip: String,
    enabled: bool,
}
#[derive(Clone, Copy, PartialEq)]
enum MenuKind {
    More,
    Python,
    History,
    Limit,
    Console,
    Confirm(u64),
}
struct Menu {
    kind: MenuKind,
    anchor: Rect,
    offset: usize,
    selected: usize,
    // Only an explicit Run that opened this picker may start a script.
    run_after_pick: Option<u64>,
    buttons: u8,
}
fn mouse_buttons() -> u8 {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON]
        .into_iter()
        .enumerate()
        .fold(0, |mask, (i, key)| {
            mask | (u8::from(unsafe { GetAsyncKeyState(key.into()) } < 0) << i)
        })
}
fn outside_run(hwnd: HWND) -> bool {
    unsafe {
        let mut p = POINT::default();
        if GetCursorPos(&mut p) == 0 {
            return false;
        }
        let target = WindowFromPoint(p);
        !target.is_null() && target != hwnd && IsChild(hwnd, target) == 0
    }
}
struct Item {
    title: String,
    detail: String,
    hint: String,
    action: Action,
    enabled: bool,
}
impl Item {
    fn command(title: &str, op: &'static str, hint: &str) -> Self {
        Self {
            title: title.into(),
            detail: String::new(),
            hint: hint.into(),
            action: Action::Command(op),
            enabled: true,
        }
    }
}
struct Visible {
    row: usize,
    source: Weak<console::Line>,
    start: usize,
    end: usize,
    rect: Rect,
    layout: IDWriteTextLayout,
    links: Vec<(Rect, Arc<console::Link>)>,
}
impl Visible {
    fn text<'a>(&self, buffer: &'a Buffer) -> Option<&'a str> {
        frame_text(buffer, self.row, &self.source, self.start..self.end)
    }
}

// Keep only the most recently drawn rows. Weak keys do not pin log text or
// force an entire partial line to be copied every time a new chunk arrives.
struct PreparedLine {
    source: Weak<console::Line>,
    cols: usize,
    pieces: Vec<(usize, usize)>,
    links: Vec<Arc<console::Link>>,
    bytes: usize,
    plain_ascii: bool,
}
#[derive(Default)]
struct LineCache(VecDeque<PreparedLine>);
impl LineCache {
    fn get(&mut self, line: &Arc<console::Line>, cols: usize) -> &PreparedLine {
        if let Some(index) = self
            .0
            .iter()
            .position(|p| p.cols == cols && same_line(&p.source, line))
        {
            if index != 0 {
                let entry = self.0.remove(index).unwrap();
                self.0.push_front(entry);
            }
        } else {
            let pieces = if cols > 0 && line.cells > cols {
                console::segments(&line.text, cols)
            } else {
                Vec::new()
            };
            let mut bytes = pieces.capacity() * size_of::<(usize, usize)>();
            let links = console::links(&line.text)
                .into_iter()
                .map(|link| {
                    bytes += size_of::<console::Link>()
                        + link.target.capacity()
                        + 3 * size_of::<usize>();
                    Arc::new(link)
                })
                .collect();
            // Allow a single oversized row to be reused by all its visible
            // segments, but do not accumulate a window full of huge indexes.
            let mut remaining = (4 * 1024 * 1024usize).saturating_sub(bytes);
            self.0.retain(|p| {
                if p.source.strong_count() == 0 || p.cols != cols || p.bytes > remaining {
                    return false;
                }
                remaining -= p.bytes;
                true
            });
            self.0.truncate(63);
            self.0.push_front(PreparedLine {
                source: Arc::downgrade(line),
                cols,
                pieces,
                links,
                bytes,
                plain_ascii: line.text.len() > 2048
                    && line.text.bytes().all(|b| (b' '..=b'~').contains(&b)),
            });
        }
        &self.0[0]
    }
}
impl PreparedLine {
    fn segment_of(&self, byte: usize) -> usize {
        self.pieces
            .partition_point(|&(_, end)| end <= byte)
            .min(self.pieces.len().saturating_sub(1))
    }
    fn segment(&self, index: usize, len: usize) -> (usize, usize) {
        self.pieces.get(index).copied().unwrap_or((0, len))
    }
    // For very long fixed-width ASCII rows the byte, cell and glyph offsets
    // coincide. Only shape a viewport plus a small margin on either side.
    fn visible_part(
        &self,
        segment: usize,
        len: usize,
        left: f32,
        width: f32,
        advance: f32,
    ) -> (usize, usize, f32) {
        if self.cols == 0 && self.plain_ascii {
            let start = ((left / advance).floor() as usize)
                .saturating_sub(8)
                .min(len);
            let end = (((left + width) / advance).ceil() as usize + 8).min(len);
            (start, end, start as f32 * advance)
        } else {
            let (a, b) = self.segment(segment, len);
            (a, b, 0.)
        }
    }
}
fn reveal_horizontal(left: f32, width: f32, start: f32, end: f32) -> f32 {
    let width = width.max(1.);
    if start >= left && end <= left + width {
        return left;
    }
    (start - (width - (end - start)).max(0.) / 2.).max(0.)
}
fn prompt_fits(end: f32, width: f32, advance: f32) -> bool {
    end >= 0. && end + 4. * advance <= width
}

// A wrapped/filter index is only needed in those modes. Normal output uses
// the retained deque directly, so millions of lines do not reflow per paint.
#[derive(Default)]
struct RowMap {
    tab: u64,
    revision: u64,
    cols: usize,
    search_version: u64,
    filter: bool,
    base: usize,
    rows: VecDeque<(usize, usize, usize)>,
    total: usize,
}
impl RowMap {
    fn reset(&mut self) {
        *self = Self::default();
    }
    fn update(
        &mut self,
        t: &Tab,
        wrap: bool,
        cols: usize,
        filter: bool,
        version: u64,
        matched: &[Match],
    ) {
        let b = t.output();
        let cols = if wrap { cols } else { 0 };
        if self.tab == t.id
            && self.revision == b.revision
            && self.cols == cols
            && self.filter == filter
            && (!filter || self.search_version == version)
        {
            return;
        }
        let rebuild = self.tab != t.id
            || self.cols != cols
            || self.filter != filter
            || filter
            || b.base < self.base
            || self
                .rows
                .back()
                .is_some_and(|r| r.0 >= b.base + b.rows.len())
            || self.revision > b.revision;
        self.tab = t.id;
        self.revision = b.revision;
        self.cols = cols;
        self.filter = filter;
        self.search_version = version;
        self.base = b.base;
        if !wrap && !filter {
            self.rows.clear();
            self.total = b.rows.len();
            return;
        }
        if rebuild {
            self.rows.clear();
            self.total = 0;
        }
        while self.rows.front().is_some_and(|r| r.0 < b.base) {
            self.rows.pop_front();
        }
        if let Some((_, start, _)) = self.rows.pop_back() {
            self.total = start;
        } else {
            self.total = 0;
        }
        let after = self.rows.back().map_or(b.base, |r| r.0 + 1);
        let mut add = |id: usize| {
            if let Some(line) = b.row(id) {
                let count = if wrap && line.cells > cols {
                    console::segments(&line.text, cols).len()
                } else {
                    1
                };
                self.rows.push_back((id, self.total, count));
                self.total += count;
            }
        };
        if filter {
            let mut prev = None;
            for m in matched {
                if prev != Some(m.row) {
                    add(m.row);
                    prev = Some(m.row);
                }
            }
        } else {
            for id in after..b.base + b.rows.len() {
                add(id);
            }
        }
        // Prefix positions remain absolute while old rows roll off.
        if let Some((_, first, _)) = self.rows.front().copied()
            && first > 0
            && (first > 1_000_000 || self.total < first)
        {
            for r in &mut self.rows {
                r.1 -= first;
            }
            self.total -= first;
        }
    }
    fn origin(&self) -> usize {
        self.rows.front().map_or(0, |r| r.1)
    }
    fn count(&self) -> usize {
        self.total.saturating_sub(self.origin())
    }
    fn at(&self, visual: usize) -> Option<(usize, usize)> {
        if self.cols == 0 && !self.filter {
            return (visual < self.total).then_some((self.base + visual, 0));
        }
        let absolute = visual + self.origin();
        let i = self.rows.partition_point(|r| r.1 + r.2 <= absolute);
        self.rows
            .get(i)
            .map(|r| (r.0, absolute.saturating_sub(r.1)))
    }
    fn position(&self, row: usize) -> Option<usize> {
        if self.cols == 0 && !self.filter {
            return row.checked_sub(self.base).filter(|i| *i < self.total);
        }
        let i = self.rows.partition_point(|r| r.0 < row);
        self.rows
            .get(i)
            .filter(|r| r.0 == row)
            .map(|r| r.1 - self.origin())
    }
}
struct SearchResult {
    epoch: u64,
    tab: u64,
    tail: Option<(usize, Weak<console::Line>)>,
    matches: Result<Vec<Match>, String>,
    jump: bool,
}

struct Edits {
    query: HWND,
    input: HWND,
    lookup: HWND,
    font: HFONT,
    mono: HFONT,
    brush: HBRUSH,
    font_key: (u32, u32),
    rects: [Rect; 3],
}
impl Default for Edits {
    fn default() -> Self {
        Self {
            query: null_mut(),
            input: null_mut(),
            lookup: null_mut(),
            font: null_mut(),
            mono: null_mut(),
            brush: null_mut(),
            font_key: (0, 0),
            rects: [Rect::default(); 3],
        }
    }
}
impl Edits {
    fn get(&self, id: usize) -> HWND {
        match id {
            QUERY => self.query,
            INPUT => self.input,
            _ => self.lookup,
        }
    }
    fn text(&self, id: usize) -> String {
        unsafe {
            let h = self.get(id);
            let n = GetWindowTextLengthW(h).max(0);
            let mut v = vec![0u16; n as usize + 1];
            let got = GetWindowTextW(h, v.as_mut_ptr(), n + 1).max(0);
            String::from_utf16_lossy(&v[..got as usize])
        }
    }
    fn set(&self, id: usize, s: &str) {
        let h = self.get(id);
        if self.text(id) != s {
            unsafe {
                SetWindowTextW(h, wide(s).as_ptr());
            }
        }
    }
    fn focus(&self, id: usize, select: bool) {
        unsafe {
            let h = self.get(id);
            if h.is_null() {
                return;
            }
            ShowWindow(h, SW_SHOWNA);
            SetFocus(h);
            if select {
                SendMessageW(h, EM_SETSEL, 0, -1);
            }
        }
    }
    fn place(&mut self, id: usize, r: Rect, visible: bool) {
        let h = self.get(id);
        if h.is_null() {
            return;
        }
        unsafe {
            if visible && r.w > 2. && r.h > 2. {
                if self.rects[id - 1] != r {
                    SetWindowPos(
                        h,
                        null_mut(),
                        r.x.round() as i32,
                        r.y.round() as i32,
                        r.w.round() as i32,
                        r.h.round() as i32,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                    self.rects[id - 1] = r;
                }
                if IsWindowVisible(h) == 0 {
                    ShowWindow(h, SW_SHOWNA);
                }
            } else if IsWindowVisible(h) != 0 {
                ShowWindow(h, SW_HIDE);
            }
        }
    }
    fn fonts(&mut self, scale: f32, size: f32) {
        let key = ((13. * scale).round() as u32, size.round() as u32);
        if key == self.font_key {
            return;
        }
        self.font_key = key;
        unsafe {
            let create = |size: u32, name: &str| {
                CreateFontW(
                    -(size as i32),
                    0,
                    0,
                    0,
                    400,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET as u32,
                    OUT_DEFAULT_PRECIS as u32,
                    CLIP_DEFAULT_PRECIS as u32,
                    CLEARTYPE_QUALITY as u32,
                    DEFAULT_PITCH as u32,
                    wide(name).as_ptr(),
                )
            };
            let font = create(key.0, "Segoe UI");
            let mono = create(key.1, paint::mono_family());
            for id in [QUERY, INPUT, LOOKUP] {
                SendMessageW(
                    self.get(id),
                    WM_SETFONT,
                    if id == INPUT {
                        mono as usize
                    } else {
                        font as usize
                    },
                    1,
                );
            }
            if !self.font.is_null() {
                DeleteObject(self.font);
            }
            if !self.mono.is_null() {
                DeleteObject(self.mono);
            }
            self.font = font;
            self.mono = mono;
        }
    }
    fn update_brush(&mut self, c: Color) {
        unsafe {
            if !self.brush.is_null() {
                DeleteObject(self.brush);
            }
            self.brush = CreateSolidBrush(colorref(c));
        }
    }
}
impl Drop for Edits {
    fn drop(&mut self) {
        unsafe {
            for resource in [self.font, self.mono, self.brush] {
                if !resource.is_null() {
                    DeleteObject(resource);
                }
            }
        }
    }
}
fn colorref([r, g, b]: Color) -> u32 {
    u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Replay {
    Bitmap,
    Top { bottom: i32 },
    Divider { top: i32, bottom: i32 },
}
impl Replay {
    fn divider(previous: i32, next: i32, content: i32) -> Self {
        Self::Divider {
            top: previous.min(next),
            bottom: previous.max(next) + content,
        }
    }
}

struct State {
    hwnd: HWND,
    send: Box<dyn Fn(Value)>,
    renderer: Option<Renderer>,
    replay_frame: Option<Replay>,
    colors: Colors,
    edits: Edits,
    prefs: Prefs,
    clip: Clip,
    tabs: Vec<Tab>,
    // An empty tool window can select a project interpreter, but must not
    // create a runnable tab for a Git comparison or a non-Python document.
    idle_project: Option<Box<Tab>>,
    active: Option<usize>,
    seq: u64,
    tab_offset: usize,
    tab_scroll_manual: bool,
    hits: Vec<Hit>,
    visible: Vec<Visible>,
    line_cache: LineCache,
    extra_row: bool,
    frame: Rect,
    viewport: Rect,
    header: Rect,
    scrollbar: Rect,
    scroll_thumb: Rect,
    hbar: Rect,
    hthumb: Rect,
    scale: f32,
    line_height: f32,
    advance: f32,
    view_rows: usize,
    layout: RowMap,
    hover: Option<Action>,
    keyboard_focus: Option<Action>,
    hover_at: Instant,
    tip_shown: bool,
    mouse: (f32, f32),
    drag: Option<Position>,
    scroll_drag: Option<(f32, usize)>,
    h_drag: Option<(f32, f32)>,
    search_open: bool,
    query: String,
    flags: SearchFlags,
    matches: Vec<Match>,
    match_cursor: Option<usize>,
    search_epoch: u64,
    search_version: u64,
    search_due: Option<(Instant, bool)>,
    search_running: bool,
    search_error: bool,
    search_tx: mpsc::Sender<SearchResult>,
    search_rx: mpsc::Receiver<SearchResult>,
    menu: Option<Menu>,
    menu_rect: Rect,
    menu_hits: usize,
    lookup: String,
    toast: Option<(String, bool, Instant)>,
    caret_visible: bool,
    blink: Instant,
}
impl State {
    fn new(send: impl Fn(Value) + 'static, renderer: Option<Renderer>, colors: Colors) -> Self {
        let (search_tx, search_rx) = mpsc::channel();
        Self {
            hwnd: null_mut(),
            send: Box::new(send),
            renderer,
            replay_frame: None,
            colors,
            edits: Edits::default(),
            prefs: Prefs::default(),
            clip: Clip::default(),
            tabs: Vec::new(),
            idle_project: None,
            active: None,
            seq: 0,
            tab_offset: 0,
            tab_scroll_manual: false,
            hits: Vec::new(),
            visible: Vec::new(),
            line_cache: LineCache::default(),
            extra_row: false,
            frame: Rect::default(),
            viewport: Rect::default(),
            header: Rect::default(),
            scrollbar: Rect::default(),
            scroll_thumb: Rect::default(),
            hbar: Rect::default(),
            hthumb: Rect::default(),
            scale: 1.,
            line_height: console_line_height(f32::from(DEFAULT_CONSOLE_SIZE)),
            advance: f32::from(DEFAULT_CONSOLE_SIZE) * 0.6,
            view_rows: 1,
            layout: RowMap::default(),
            hover: None,
            keyboard_focus: None,
            hover_at: Instant::now(),
            tip_shown: false,
            mouse: (-1., -1.),
            drag: None,
            scroll_drag: None,
            h_drag: None,
            search_open: false,
            query: String::new(),
            flags: SearchFlags::default(),
            matches: Vec::new(),
            match_cursor: None,
            search_epoch: 0,
            search_version: 0,
            search_due: None,
            search_running: false,
            search_error: false,
            search_tx,
            search_rx,
            menu: None,
            menu_rect: Rect::default(),
            menu_hits: 0,
            lookup: String::new(),
            toast: None,
            caret_visible: true,
            blink: Instant::now(),
        }
    }
    fn active(&self) -> Option<&Tab> {
        self.active.and_then(|i| self.tabs.get(i))
    }
    fn python_target(&self) -> Option<&Tab> {
        self.active().or(self.idle_project.as_deref())
    }
    fn active_mut(&mut self) -> Option<&mut Tab> {
        self.active.and_then(|i| self.tabs.get_mut(i))
    }
    fn emit(&self, msg: Value) {
        (self.send)(msg);
    }
    fn op(&self, op: &str) {
        self.emit(json!({"op":op}));
    }
    fn task(&self, op: &str) {
        if let Some(t) = self.active() {
            self.emit(json!({"op":op,"id":t.id,"req":t.req}));
        }
    }
    fn redraw(&self) {
        if self.hwnd.is_null() {
            return;
        }
        unsafe {
            InvalidateRect(self.hwnd, null(), 0);
        }
    }
    fn focus(&self) {
        if self.hwnd.is_null() {
            return;
        }
        unsafe {
            SetFocus(self.hwnd);
        }
    }
    fn notify(&mut self, s: impl Into<String>, bad: bool) {
        self.toast = Some((s.into(), bad, Instant::now()));
    }
    fn select(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        self.active = Some(i);
        self.drag = None;
        self.tab_scroll_manual = false;
        self.keyboard_focus = None;
        self.close_menu();
        self.layout.reset();
        let draft = self.tabs[i].draft.clone();
        self.edits.set(INPUT, &draft);
        self.reset_search(true);
        self.focus();
    }
    fn close_menu(&mut self) {
        if self.menu.take().is_some() {
            self.keyboard_focus = None;
            self.menu_rect = Rect::default();
            self.hover = None;
            self.tip_shown = false;
            self.redraw();
        }
        self.edits.place(LOOKUP, Rect::default(), false);
    }
    fn check_menu_click(&mut self) {
        // Nonactivating windows can receive clicks without sending Run a
        // focus change. Check only new presses while a popup is open.
        if let Some(menu) = &mut self.menu {
            let buttons = mouse_buttons();
            let previous = std::mem::replace(&mut menu.buttons, buttons);
            if buttons & !previous != 0 && outside_run(self.hwnd) {
                self.close_menu();
            }
        }
    }
    fn dismiss_outside(&mut self, x: f32, y: f32) {
        if self.menu.is_some() && !self.menu_rect.contains(x, y) {
            self.close_menu();
        }
    }
    fn python_picker_open(&self) -> bool {
        self.menu
            .as_ref()
            .is_some_and(|m| m.kind == MenuKind::Python)
    }
    fn set_clip(&mut self, clip: Clip) {
        if self.clip == clip {
            return;
        }
        self.clip = clip;
        // A first Run may request a Python selection before the host has
        // measured its terminal. Keep the same picker through those frames.
        if !self.python_picker_open() {
            self.close_menu();
        }
        // Dock presents after updating the window region. Invalidating
        // before SetWindowRgn can trigger a second, old-region paint.
    }
    fn reset_search(&mut self, jump: bool) {
        self.search_epoch += 1;
        self.search_version += 1;
        self.matches.clear();
        self.match_cursor = None;
        self.search_error = false;
        self.layout.reset();
        self.search_due = (self.search_open && !self.query.is_empty())
            .then(|| (Instant::now() + Duration::from_millis(45), jump));
    }
    fn refresh_search(&mut self) {
        if self.search_open && !self.query.is_empty() && self.search_due.is_none() {
            self.search_due = Some((Instant::now() + Duration::from_millis(230), false));
        }
    }
    fn begin(&mut self) {
        let Some(i) = self.active else { return };
        self.launch(i, true);
    }
    fn launch(&mut self, i: usize, activate: bool) {
        if self.tabs[i].after_exit == AfterExit::Close {
            return;
        }
        if self.tabs[i]
            .py
            .as_ref()
            .is_none_or(|p| !self.tabs[i].choices.iter().any(|c| &c.path == p))
        {
            if activate {
                self.open_menu(MenuKind::Python, self.anchor("python"));
                if let Some(menu) = &mut self.menu {
                    menu.run_after_pick = Some(self.tabs[i].id);
                }
            } else {
                self.notify("请先选择 Python 解释器", false);
            }
            return;
        }
        if self.tabs[i].running() && !self.tabs[i].pinned {
            self.stop_active(AfterExit::Restart, false);
            return;
        }
        let old = &self.tabs[i];
        self.seq += 1;
        let mut tab = Tab::new(
            old.req.clone(),
            old.choices.clone(),
            old.py.clone(),
            self.seq,
        );
        tab.state = TaskState::Starting;
        let msg = json!({"op":"run","id":tab.id,"req":tab.req});
        let target = if old.pinned {
            self.tabs.push(tab);
            self.tabs.len() - 1
        } else {
            self.tabs[i] = tab;
            i
        };
        if activate {
            self.select(target);
        } else if self.active == Some(target) {
            // A delayed restart must not focus the console or discard a search/menu.
            self.drag = None;
            self.edits.set(INPUT, "");
            self.reset_search(false);
        }
        self.emit(msg);
    }
    fn stop(&mut self) {
        self.stop_active(AfterExit::Keep, false);
    }
    fn stop_active(&mut self, next: AfterExit, force: bool) {
        if let Some(t) = self.active_mut()
            && let Some(op) = t.request_stop(next, force)
        {
            let id = t.id;
            self.emit(json!({"op":op,"id":id}));
        }
    }
    fn close_tab(&mut self, id: u64) {
        let Some(i) = self.tabs.iter().position(|t| t.id == id) else {
            return;
        };
        if self.tabs[i].running() {
            self.open_menu(MenuKind::Confirm(id), self.anchor("more"));
            return;
        }
        let active = self.active;
        self.tabs.remove(i);
        self.tab_offset = self.tab_offset.min(self.tabs.len().saturating_sub(1));
        if self.tabs.is_empty() {
            self.active = None;
            self.op("close");
        } else if active == Some(i) {
            self.select(i.saturating_sub(1).min(self.tabs.len() - 1));
        } else if active.is_some_and(|a| a > i) {
            self.active = active.map(|a| a - 1);
        }
    }
    fn receive(&mut self, msg: &Value) {
        let kind = msg[0].as_str().unwrap_or_default();
        match kind {
            "batch" => {
                if let Some(batch) = msg[1].as_array() {
                    for v in batch {
                        self.receive(v);
                    }
                }
            }
            "prefs" => {
                if let Ok(p) = serde_json::from_value::<Prefs>(msg[1].clone()) {
                    let changed = self.prefs.limit != p.limit;
                    self.prefs = p;
                    if changed {
                        for t in &mut self.tabs {
                            let old = t.buffer.base;
                            t.buffer.trim(self.prefs.limit);
                            if let Some(b) = &mut t.paused {
                                b.trim(self.prefs.limit);
                            }
                            t.after_trim(old);
                        }
                        self.reset_search(false);
                    }
                    self.layout.reset();
                }
            }
            "theme" => {
                if let Some(css) = msg[1].as_str() {
                    self.colors = Colors::from_css(css);
                    self.edits.update_brush(self.colors.get("bg"));
                    unsafe {
                        for id in [QUERY, INPUT, LOOKUP] {
                            InvalidateRect(self.edits.get(id), null(), 1);
                        }
                    }
                }
            }
            "request" => {
                let (Ok(req), Ok(choices)) = (
                    serde_json::from_value::<Request>(msg[1].clone()),
                    serde_json::from_value::<Vec<Python>>(msg[2].clone()),
                ) else {
                    return;
                };
                let py = serde_json::from_value::<Option<PathBuf>>(msg[3].clone()).unwrap_or(None);
                let action = req.action.clone();
                for t in &mut self.tabs {
                    if t.req.root == req.root {
                        t.choices = choices.clone();
                        t.py = py.clone();
                    }
                }
                if action == "show" && self.active.is_some() {
                    return;
                }
                if action == "show" && req.file.as_os_str().is_empty() {
                    self.idle_project = Some(Box::new(Tab::new(req, choices, py, 0)));
                    self.redraw();
                    return;
                }
                self.idle_project = None;
                let i = self
                    .tabs
                    .iter()
                    .position(|t| !t.pinned && t.req.file == req.file && t.req.root == req.root)
                    .unwrap_or_else(|| {
                        self.seq += 1;
                        self.tabs.push(Tab::new(
                            req.clone(),
                            choices.clone(),
                            py.clone(),
                            self.seq,
                        ));
                        self.tabs.len() - 1
                    });
                self.tabs[i].req = req;
                self.tabs[i].choices = choices;
                self.tabs[i].py = py;
                self.select(i);
                if action == "run" {
                    self.begin();
                } else if action == "choose" {
                    self.open_menu(MenuKind::Python, self.anchor("python"));
                }
            }
            "error" | "notice" => self.notify(msg[1].as_str().unwrap_or_default(), kind == "error"),
            "stop" => self.stop(),
            "choices" => {
                let (Ok(root), Ok(choices)) = (
                    serde_json::from_value::<PathBuf>(msg[1].clone()),
                    serde_json::from_value::<Vec<Python>>(msg[2].clone()),
                ) else {
                    return;
                };
                let py = serde_json::from_value::<Option<PathBuf>>(msg[3].clone()).unwrap_or(None);
                for t in self.tabs.iter_mut().chain(self.idle_project.as_deref_mut()) {
                    if t.req.root == root {
                        t.choices = choices.clone();
                        t.py = py.clone();
                    }
                }
                if msg[4].as_bool() == Some(true) {
                    // The current picker reads t.choices directly. Never reopen a
                    // picker dismissed while the rescan was in flight.
                    return;
                }
                if !self.python_target().is_some_and(|t| {
                    Some(t.id) == msg[5].as_u64() && t.req.root == root && t.py.is_some()
                }) {
                    return;
                }
                if msg[6] == true {
                    self.begin();
                } else if let Some(path) = py {
                    let selected = crate::settings::key(&path);
                    let label = choices
                        .iter()
                        .find(|p| crate::settings::key(&p.path) == selected)
                        .map(python_label)
                        .unwrap_or_else(|| crate::settings::python_name(&path));
                    self.notify(format!("下一次运行使用 {label}"), false);
                }
            }
            _ => {
                let Some(id) = msg[1].as_u64() else { return };
                let Some(i) = self.tabs.iter().position(|t| t.id == id) else {
                    return;
                };
                let limit = self.prefs.limit;
                let t = &mut self.tabs[i];
                let matched_tail = self
                    .matches
                    .last()
                    .filter(|m| {
                        self.active == Some(i)
                            && t.buffer.partial
                            && t.buffer.last_id() == Some(m.row)
                    })
                    .and_then(|m| Some((m.row, Arc::downgrade(t.buffer.shared_row(m.row)?))));
                match kind {
                    "started" => {
                        if t.state != TaskState::Stopping {
                            t.state = TaskState::Busy;
                        }
                        let quote = |s: &str| {
                            if s.contains(char::is_whitespace) {
                                format!("\"{s}\"")
                            } else {
                                s.into()
                            }
                        };
                        let s = format!(
                            "{} {}\n",
                            quote(msg[3].as_str().unwrap_or_default()),
                            quote(&t.req.file.to_string_lossy())
                        );
                        t.write(&s, Ink::Output, false, limit);
                    }
                    "text" => {
                        let ink = if msg[2].as_bool() == Some(true) {
                            Ink::Error
                        } else {
                            Ink::Output
                        };
                        t.write(msg[3].as_str().unwrap_or_default(), ink, true, limit);
                    }
                    "exit" | "failed" => {
                        t.code = Some(if kind == "failed" {
                            -1
                        } else {
                            msg[2].as_i64().unwrap_or(-1) as i32
                        });
                        t.state = TaskState::Done;
                        t.editing = false;
                        t.draft.clear();
                        if kind == "failed" {
                            t.write(
                                &format!("{}\n", msg[2].as_str().unwrap_or_default()),
                                Ink::Error,
                                false,
                                limit,
                            );
                        }
                        let gap = if t.live().partial { "\n\n" } else { "\n" };
                        t.write(
                            &format!("{gap}进程已结束，退出代码为 {}\n", t.code.unwrap()),
                            Ink::Output,
                            false,
                            limit,
                        );
                        match std::mem::replace(&mut t.after_exit, AfterExit::Keep) {
                            AfterExit::Close => {
                                self.close_tab(id);
                                return;
                            }
                            AfterExit::Restart => {
                                self.launch(i, false);
                                return;
                            }
                            AfterExit::Keep => {}
                        }
                        if self.active == Some(i) {
                            self.edits.set(INPUT, "");
                            if unsafe { GetFocus() } == self.edits.input {
                                self.focus();
                            }
                        }
                    }
                    _ => {}
                }
                if self.active == Some(i) {
                    let buffer = &self.tabs[i].buffer;
                    self.drag = self.drag.and_then(|a| valid_position(buffer, a));
                    if let Some((row, source)) = matched_tail
                        && buffer
                            .shared_row(row)
                            .is_none_or(|l| !same_line(&source, l))
                    {
                        self.matches
                            .truncate(self.matches.partition_point(|m| m.row < row));
                        self.match_cursor = self.match_cursor.filter(|&j| j < self.matches.len());
                        self.search_version += 1;
                    }
                    self.refresh_search();
                }
            }
        }
    }
    fn start_search(&mut self) {
        if self.search_running {
            return;
        }
        let Some((at, jump)) = self.search_due else {
            return;
        };
        if Instant::now() < at {
            return;
        }
        self.search_due = None;
        let Some(t) = self.active() else { return };
        if self.query.is_empty() || !self.search_open {
            return;
        }
        let epoch = self.search_epoch;
        let tab = t.id;
        let base = t.buffer.base;
        let tail = t
            .buffer
            .last_id()
            .filter(|_| t.buffer.partial)
            .and_then(|id| Some((id, Arc::downgrade(t.buffer.shared_row(id)?))));
        let rows: Vec<_> = t.buffer.rows.iter().cloned().collect();
        let query = self.query.clone();
        let flags = self.flags;
        let tx = self.search_tx.clone();
        let hwnd = self.hwnd as usize;
        self.search_running = true;
        std::thread::spawn(move || {
            let matches = console::find(&rows, base, &query, flags);
            let _ = tx.send(SearchResult {
                epoch,
                tab,
                tail,
                matches,
                jump,
            });
            unsafe {
                PostMessageW(hwnd as HWND, SEARCH_READY, 0, 0);
            }
        });
    }
    fn search_result(&mut self) {
        while let Ok(result) = self.search_rx.try_recv() {
            self.search_running = false;
            if result.epoch != self.search_epoch || self.active().is_none_or(|t| t.id != result.tab)
            {
                continue;
            }
            let buffer = &self.active().unwrap().buffer;
            let stale = result.tail.and_then(|(id, source)| {
                buffer
                    .shared_row(id)
                    .is_none_or(|l| !same_line(&source, l))
                    .then_some(id)
            });
            let old = self.match_cursor;
            match result.matches {
                Ok(mut m) => {
                    m.retain(|x| x.row >= buffer.base && Some(x.row) != stale);
                    if stale.is_some() && result.jump && m.is_empty() {
                        self.search_due = Some((Instant::now() + Duration::from_millis(100), true));
                    }
                    self.matches = m;
                    self.search_error = false;
                    self.match_cursor = if self.matches.is_empty() {
                        None
                    } else {
                        Some(
                            if result.jump
                                || old.is_none()
                                || self.active().is_some_and(|t| t.follow)
                            {
                                self.matches.len() - 1
                            } else {
                                old.unwrap().min(self.matches.len() - 1)
                            },
                        )
                    };
                    if self.matches.len() == 150_000 {
                        self.notify("匹配已达到 150,000 处，请缩小范围", false);
                    }
                }
                Err(_) => {
                    self.matches.clear();
                    self.match_cursor = None;
                    self.search_error = true;
                }
            }
            self.search_version += 1;
            self.layout.reset();
            if result.jump {
                self.reveal_match();
            }
        }
        self.start_search();
        self.redraw();
    }
    fn current_match(&self) -> Option<Match> {
        self.match_cursor.and_then(|i| self.matches.get(i)).copied()
    }
    fn update_layout(&mut self) {
        let Some(i) = self.active else {
            self.layout.reset();
            return;
        };
        let cols = ((self.viewport.w - 22. * self.scale) / self.advance.max(1.))
            .floor()
            .max(8.) as usize;
        let filter = self.flags.filter && self.search_open && !self.query.is_empty();
        self.layout.update(
            &self.tabs[i],
            self.prefs.wrap,
            cols,
            filter,
            self.search_version,
            &self.matches,
        );
    }
    fn reveal_position(&mut self, row: usize, start: usize, end: usize) {
        self.update_layout();
        let Some(i) = self.active else { return };
        let Some(pos) = self.layout.position(row) else {
            return;
        };
        let t = &mut self.tabs[i];
        let Some(line) = t.buffer.shared_row(row) else {
            return;
        };
        let Some(found) = line.text.get(start..end) else {
            return;
        };
        let prepared = self.line_cache.get(line, self.layout.cols);
        let visual = pos + prepared.segment_of(start);
        if self.layout.cols == 0 {
            let width = self.viewport.w - 29. * self.scale;
            let bounds = if !prepared.plain_ascii && !line.text.is_ascii() {
                self.renderer
                    .as_ref()
                    .and_then(|r| {
                        r.layout(
                            &line.text,
                            self.prefs.size as f32 * self.scale,
                            true,
                            width.max(line.cells as f32 * self.advance + 30. * self.scale),
                            self.line_height,
                        )
                    })
                    .map(|layout| {
                        let a = paint::caret(&layout, &line.text, start);
                        let b = paint::caret(&layout, &line.text, end);
                        (a.min(b), a.max(b))
                    })
            } else {
                None
            };
            let (a, b) = bounds.unwrap_or_else(|| {
                let before = if prepared.plain_ascii {
                    start
                } else {
                    console::cells(&line.text[..start], 0)
                };
                let cells = if prepared.plain_ascii {
                    found.len()
                } else {
                    console::cells(found, before)
                };
                (
                    before as f32 * self.advance,
                    (before + cells) as f32 * self.advance,
                )
            });
            t.left = reveal_horizontal(t.left, width, a, b.max(a + self.advance));
        }
        t.follow = false;
        t.top = visual.saturating_sub(self.view_rows / 2);
    }
    fn reveal_match(&mut self) {
        if let Some(m) = self.current_match() {
            self.reveal_position(m.row, m.start, m.end);
        }
    }
    fn step(&mut self, n: i32) {
        let count = self.matches.len();
        if count == 0 {
            self.reset_search(true);
            return;
        }
        self.match_cursor = Some(
            (self.match_cursor.unwrap_or(0) as isize + n as isize).rem_euclid(count as isize)
                as usize,
        );
        self.reveal_match();
    }
    fn open_search(&mut self) {
        if self.search_open {
            // Re-focus without replacing typed text with an old console
            // selection or moving the user back to the last match.
            self.edits.focus(QUERY, true);
            return;
        }
        self.search_open = true;
        // The query is single-line. Inspect only that row, so Ctrl+A then
        // Ctrl+F never copies an entire console just to reject multiple lines.
        if let Some(t) = self.active()
            && let Some((a, b)) = t.selected()
            && a.row == b.row
            && let Some(line) = t.output().row(a.row)
            && let Some(s) = line.text.get(a.byte..b.byte)
        {
            // SetWindowTextW bypasses EM_SETLIMITTEXT. Keep the same bound
            // as typing and paste without cutting through a surrogate pair.
            if s.encode_utf16().nth(EDIT_LIMIT).is_none() {
                self.query = s.to_owned();
            } else {
                self.notify(QUERY_TOO_LONG, true);
            }
        }
        self.edits.set(QUERY, &self.query);
        self.reset_search(true);
        self.edits.focus(QUERY, true);
    }
    fn dismiss_search(&mut self) {
        self.search_open = false;
        self.flags.filter = false;
        self.reset_search(false);
        self.edits.place(QUERY, Rect::default(), false);
        self.focus();
    }
    fn input_focus(&mut self) {
        if let Some(t) = self.active_mut().filter(|t| t.can_type()) {
            t.editing = true;
            t.follow = true;
            t.caret = None;
            t.selection = None;
            t.highlight = None;
            let draft = t.draft.clone();
            self.flags.filter = false;
            self.layout.reset();
            self.edits.set(INPUT, &draft);
            self.edits.focus(INPUT, false);
        }
    }
    fn send_input(&mut self) {
        let text = self.edits.text(INPUT);
        let limit = self.prefs.limit;
        if let Some(t) = self.active_mut().filter(|t| t.can_type()) {
            let msg = json!({"op":"stdin","id":t.id,"req":t.req,"text":text});
            t.editing = false;
            t.follow = true;
            t.draft.clear();
            t.write(&format!("{text}\n"), Ink::Input, false, limit);
            self.edits.set(INPUT, "");
            self.emit(msg);
            self.focus();
        }
    }
    fn selected_text(&self) -> Option<String> {
        let t = self.active()?;
        let (a, b) = t.selected()?;
        Some(self.collect_text(t, Some((a, b))))
    }
    fn collect_text(&self, t: &Tab, range: Option<(Position, Position)>) -> String {
        let b = t.output();
        let mut out = String::new();
        let mut first = true;
        let filtered = self.flags.filter && self.search_open && !self.query.is_empty();
        let matches = if filtered {
            self.matches.iter().map(|m| m.row).collect::<BTreeSet<_>>()
        } else {
            BTreeSet::new()
        };
        for (i, line) in b.rows.iter().enumerate() {
            let id = b.base + i;
            if filtered && !matches.contains(&id) {
                continue;
            }
            let (s, e) = if let Some((a, z)) = range {
                if id < a.row || id > z.row {
                    continue;
                }
                (
                    if id == a.row {
                        a.byte.min(line.text.len())
                    } else {
                        0
                    },
                    if id == z.row {
                        z.byte.min(line.text.len())
                    } else {
                        line.text.len()
                    },
                )
            } else {
                (0, line.text.len())
            };
            if !first {
                out.push_str("\r\n");
            }
            first = false;
            if let Some(part) = line.text.get(s..e) {
                out.push_str(part);
            }
        }
        out
    }
    fn shown_text(&self) -> String {
        self.active()
            .map_or(String::new(), |t| self.collect_text(t, None))
    }
    fn copy(&mut self, text: String) {
        use windows_sys::Win32::System::{DataExchange::*, Memory::*, Ole::CF_UNICODETEXT};
        let data = wide(&text);
        let success = unsafe {
            if OpenClipboard(self.hwnd) == 0 {
                false
            } else {
                let memory = GlobalAlloc(GMEM_MOVEABLE, data.len() * 2);
                let mut transferred = false;
                if !memory.is_null() {
                    let target = GlobalLock(memory) as *mut u16;
                    if !target.is_null() {
                        std::ptr::copy_nonoverlapping(data.as_ptr(), target, data.len());
                        GlobalUnlock(memory);
                        if EmptyClipboard() != 0 {
                            transferred =
                                !SetClipboardData(CF_UNICODETEXT as u32, memory).is_null();
                        }
                    }
                    if !transferred {
                        GlobalFree(memory);
                    }
                }
                CloseClipboard();
                transferred
            }
        };
        self.notify(
            if success {
                "已复制"
            } else {
                "无法访问剪贴板"
            },
            !success,
        );
    }
    fn go_error(&mut self, n: i32) {
        let Some(t) = self.active() else { return };
        let rows: Vec<_> = t
            .buffer
            .rows
            .iter()
            .enumerate()
            .filter(|(_, l)| console::links(&l.text).iter().any(|l| l.line > 0))
            .map(|(i, _)| t.buffer.base + i)
            .collect();
        if rows.is_empty() {
            self.notify("未找到可跳转的 Python 错误位置", false);
            return;
        }
        let ix = t.highlight.and_then(|r| rows.iter().position(|v| *v == r));
        let pos = ix.map_or(if n > 0 { 0 } else { rows.len() - 1 }, |i| {
            (i as isize + n as isize).rem_euclid(rows.len() as isize) as usize
        });
        let row = rows[pos];
        let t = self.active_mut().unwrap();
        t.highlight = Some(row);
        t.caret = Some(Position { row, byte: 0 });
        self.reveal_position(row, 0, 0);
        self.focus();
    }
    fn set_font(&mut self, delta: i32) {
        self.prefs.size = if delta == 0 {
            u32::from(DEFAULT_CONSOLE_SIZE)
        } else {
            (self.prefs.size as i32 + delta).clamp(10, 28) as u32
        };
        self.layout.reset();
        self.emit(json!({"op":"style","wrap":self.prefs.wrap,"size":self.prefs.size}));
    }
    fn open_menu(&mut self, kind: MenuKind, anchor: Rect) {
        self.close_menu();
        let selected = if kind == MenuKind::Python {
            self.python_target()
                .and_then(|t| {
                    t.choices
                        .iter()
                        .position(|p| Some(&p.path) == t.py.as_ref())
                })
                .unwrap_or(0)
        } else {
            0
        };
        self.menu = Some(Menu {
            kind,
            anchor,
            offset: selected.saturating_sub(2),
            selected,
            run_after_pick: None,
            buttons: mouse_buttons(),
        });
        self.lookup = if kind == MenuKind::Limit {
            self.prefs.limit.to_string()
        } else {
            String::new()
        };
        if matches!(kind, MenuKind::Python | MenuKind::Limit) {
            self.edits.set(LOOKUP, &self.lookup);
            self.edits.focus(LOOKUP, kind == MenuKind::Limit);
        } else {
            self.focus();
        }
    }
    fn anchor(&self, op: &str) -> Rect {
        self.hits
            .iter()
            .find(|h| matches!(h.action,Action::Command(a) if a==op))
            .map_or(
                Rect::new(self.frame.x + 40., self.frame.y + 40., 22., 22.),
                |h| h.rect,
            )
    }

    fn request_python(&mut self, op: &str, path: Option<PathBuf>) {
        let Some(menu) = self.menu.as_ref().filter(|m| m.kind == MenuKind::Python) else {
            return;
        };
        if let Some(t) = self.python_target() {
            self.emit(json!({
                "op":op, "id":t.id, "req":t.req, "text":path,
                "runAfterPick":menu.run_after_pick == Some(t.id),
            }));
        }
        if op != "refresh" {
            self.close_menu();
        }
    }
    fn action(&mut self, action: Action) {
        match action {
            Action::Tab(id) => {
                if let Some(i) = self.tabs.iter().position(|t| t.id == id) {
                    self.select(i);
                }
            }
            Action::Close(id) => self.close_tab(id),
            Action::Confirm(id) => {
                self.close_menu();
                if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
                    if !t.running() {
                        // The process can exit while the confirmation is open.
                        self.close_tab(id);
                    } else if let Some(op) = t.request_stop(AfterExit::Close, true) {
                        self.emit(json!({"op":op,"id":id}));
                    }
                }
            }
            Action::Pick(path) => self.request_python("choose", Some(path)),
            Action::History(i) => {
                if let Some(h) = self.prefs.history.get(i) {
                    self.emit(json!({"op":"again","req":h.request}));
                }
                self.close_menu();
            }
            Action::Limit(n) => {
                self.lookup = n.to_string();
                self.edits.set(LOOKUP, &self.lookup);
                self.edits.focus(LOOKUP, true);
            }
            Action::Link(text, line) => {
                if let Some(t) = self.active() {
                    self.emit(json!({"op":if line>0{"jump"}else{"url"},"req":t.req,"text":text,"line":line}));
                }
            }
            Action::Command(op) => self.command(op),
            Action::Scroll | Action::Horizontal => {}
        }
        self.redraw();
    }
    fn command(&mut self, op: &str) {
        match op {
            "rerun" => self.begin(),
            "stop" => self.stop(),
            "python" => {
                if self.python_target().is_some() {
                    self.open_menu(MenuKind::Python, self.anchor("python"));
                }
            }
            "more" => self.open_menu(MenuKind::More, self.anchor("more")),
            "history" => self.open_menu(MenuKind::History, self.anchor("more")),
            "limit" => self.open_menu(MenuKind::Limit, self.anchor("more")),
            "clear" => {
                self.drag = None;
                if let Some(t) = self.active_mut() {
                    t.buffer.clear();
                    if let Some(b) = &mut t.paused {
                        b.clear();
                    }
                    t.top = 0;
                    t.left = 0.;
                    t.follow = true;
                    t.selection = None;
                    t.caret = None;
                    t.highlight = None;
                }
                self.close_menu();
                self.reset_search(false);
                self.focus();
            }
            "pause" => {
                if let Some(t) = self.active_mut() {
                    if let Some(b) = t.paused.take() {
                        let old = t.buffer.base;
                        t.buffer = b;
                        t.after_trim(old);
                    } else if t.running() {
                        t.paused = Some(t.buffer.clone());
                    }
                }
                self.close_menu();
                self.reset_search(false);
                self.focus();
            }
            "follow" => {
                if let Some(t) = self.active_mut() {
                    t.caret = None;
                    t.follow = true;
                }
                self.close_menu();
                self.focus();
            }
            "scrollPause" => {
                if let Some(t) = self.active_mut() {
                    t.follow = false;
                }
                self.close_menu();
            }
            "pin" => {
                if let Some(t) = self.active_mut() {
                    t.pinned = !t.pinned;
                }
                self.close_menu();
            }
            "wrap" => {
                self.prefs.wrap = !self.prefs.wrap;
                self.layout.reset();
                self.emit(json!({"op":"style","wrap":self.prefs.wrap,"size":self.prefs.size}));
            }
            "find" => {
                self.close_menu();
                self.open_search();
            }
            "dismiss" => self.dismiss_search(),
            "erase" => {
                self.query.clear();
                self.edits.set(QUERY, "");
                self.reset_search(false);
                self.edits.focus(QUERY, true);
            }
            "case" | "word" | "regex" | "filter" => {
                match op {
                    "case" => self.flags.case = !self.flags.case,
                    "word" => self.flags.word = !self.flags.word,
                    "regex" => self.flags.regex = !self.flags.regex,
                    _ => self.flags.filter = !self.flags.filter,
                }
                self.reset_search(true);
                self.edits.focus(QUERY, false);
            }
            "prev" => self.step(-1),
            "next" => self.step(1),
            "up" => self.go_error(-1),
            "down" => self.go_error(1),
            "copy" => {
                if let Some(s) = self.selected_text() {
                    self.copy(s);
                }
                self.close_menu();
            }
            "copyAll" => {
                self.copy(self.shown_text());
                self.close_menu();
            }
            "export" => {
                self.close_menu();
                self.emit(json!({"op":"export","text":self.shown_text()}));
            }
            "print" => {
                self.close_menu();
                self.emit(json!({"op":"print","text":self.shown_text()}));
            }
            "fontUp" => {
                self.close_menu();
                self.set_font(1);
            }
            "fontDown" => {
                self.close_menu();
                self.set_font(-1);
            }
            "fontReset" => self.set_font(0),
            "stdin" => self.input_focus(),
            "eof" => {
                self.task("eof");
                if let Some(t) = self.active_mut() {
                    t.eof = true;
                    t.editing = false;
                }
                self.focus();
            }
            "applyLimit" => {
                if let Ok(n) = self.lookup.parse::<u64>() {
                    if crate::settings::valid_limit(n) {
                        self.close_menu();
                        self.emit(json!({"op":"limit","lines":n}));
                        self.focus();
                    }
                }
            }
            "cancel" => {
                self.close_menu();
                self.focus();
            }
            "browse" | "refresh" => self.request_python(op, None),
            "kill" => {
                self.stop_active(AfterExit::Keep, true);
                self.close_menu();
            }
            "historyClear" => {
                self.op(op);
                self.close_menu();
            }
            "dock" | "max" | "hide" | "toggle" | "close" => {
                self.close_menu();
                self.op(op);
            }
            _ => {}
        }
    }
}

fn icon(c: &Canvas, name: &str, r: Rect, color: Color) {
    let d = r.w.min(r.h) / 24.;
    let x = r.x + (r.w - 24. * d) / 2.;
    let y = r.y + (r.h - 24. * d) / 2.;
    let l = |a: f32, b: f32, g: f32, h: f32| {
        c.line(
            x + a * d,
            y + b * d,
            x + g * d,
            y + h * d,
            color,
            1.65 * d.max(0.7),
        )
    };
    let path = |points: &[(f32, f32)]| {
        for p in points.windows(2) {
            l(p[0].0, p[0].1, p[1].0, p[1].1);
        }
    };
    let circle = |a: f32, b: f32, rad: f32, fill: bool| {
        c.circle(x + a * d, y + b * d, rad * d, color, fill, 1.7 * d.max(0.7))
    };
    match name {
        "python" => {
            // Winc's file marks are small strokes, independent of the UI font.
            let s = 2. * d;
            for (a, b, end_x, end_y) in [
                (1., 9.4, 1., 2.5),
                (1., 3., 4., 3.),
                (3.7, 2.9, 5.1, 4.1),
                (5., 3.8, 5., 5.2),
                (5.1, 4.9, 3.7, 6.1),
                (4., 6., 1., 6.),
                (6.7, 2.7, 9.1, 6.3),
                (11.3, 2.7, 8.9, 6.3),
                (9., 6., 9., 9.4),
            ] {
                c.line(x + a * s, y + b * s, x + end_x * s, y + end_y * s, color, 1.25 * s);
            }
        }
        "max" => {
            path(&[(14., 5.), (19., 5.), (19., 10.)]);
            l(19., 5., 13., 11.);
            path(&[(10., 19.), (5., 19.), (5., 14.)]);
            l(5., 19., 11., 13.);
        }
        "restore" => {
            path(&[(19., 10.), (14., 10.), (14., 5.)]);
            l(14., 10., 20., 4.);
            path(&[(5., 14.), (10., 14.), (10., 19.)]);
            l(10., 14., 4., 20.);
        }
        "dock" => {
            path(&[(3., 4.), (21., 4.), (21., 20.), (3., 20.), (3., 4.)]);
            l(3., 14., 21., 14.);
        }
        "hide" => {
            path(&[(6., 6.), (12., 12.), (18., 6.)]);
            l(6., 17., 18., 17.);
        }
        "close" | "erase" | "dismiss" => {
            l(6., 6., 18., 18.);
            l(6., 18., 18., 6.);
        }
        "rerun" => {
            path(&[
                (18., 9.),
                (17., 6.),
                (13., 4.),
                (9., 4.),
                (5., 7.),
                (4., 12.),
                (6., 17.),
                (10., 19.),
            ]);
            path(&[(18., 4.), (18., 9.), (13., 9.)]);
            path(&[(14., 13.), (20., 17.), (14., 21.), (14., 13.)]);
        }
        "stop" => {
            c.round(
                Rect::new(x + 5. * d, y + 5. * d, 14. * d, 14. * d),
                2. * d,
                color,
            );
        }
        "more" => {
            for b in [5., 12., 19.] {
                circle(12., b, 1.5, true);
            }
        }
        "up" | "prev" => {
            l(12., 20., 12., 4.);
            path(&[(3.5, 11.5), (12., 4.), (20.5, 11.5)]);
        }
        "down" | "next" => {
            l(12., 4., 12., 20.);
            path(&[(3.5, 12.5), (12., 20.), (20.5, 12.5)]);
        }
        "wrap" => {
            l(3., 5., 21., 5.);
            path(&[
                (3., 11.),
                (17., 11.),
                (20., 13.),
                (20., 16.),
                (16., 18.),
                (11., 18.),
            ]);
            path(&[(14., 14.), (10., 18.), (14., 22.)]);
            l(3., 17., 7., 17.);
        }
        "follow" => {
            l(4., 20., 20., 20.);
            l(12., 3., 12., 16.);
            path(&[(7., 11.), (12., 16.), (17., 11.)]);
        }
        "clear" => {
            l(4., 6., 20., 6.);
            path(&[(9., 6.), (9., 3.), (15., 3.), (15., 6.)]);
            path(&[(6., 8.), (7., 21.), (17., 21.), (18., 8.)]);
            l(10., 10., 10., 17.);
            l(14., 10., 14., 17.);
        }
        "print" => {
            path(&[(6., 9.), (6., 3.), (18., 3.), (18., 9.)]);
            path(&[
                (6., 17.),
                (4., 17.),
                (4., 9.),
                (20., 9.),
                (20., 17.),
                (18., 17.),
            ]);
            path(&[(6., 14.), (18., 14.), (18., 21.), (6., 21.), (6., 14.)]);
            l(17., 11., 18., 11.);
        }
        "find" => {
            circle(10., 10., 7., false);
            l(15., 15., 21., 21.);
        }
        "filter" => path(&[
            (3., 4.),
            (21., 4.),
            (14., 11.),
            (14., 17.),
            (10., 20.),
            (10., 11.),
            (3., 4.),
        ]),
        "export" => {
            path(&[
                (5., 3.),
                (15., 3.),
                (20., 8.),
                (20., 21.),
                (5., 21.),
                (5., 3.),
            ]);
            path(&[(15., 3.), (15., 8.), (20., 8.)]);
            l(9., 12., 16., 12.);
            l(9., 16., 15., 16.);
        }
        "pin" => {
            l(8., 3., 16., 3.);
            path(&[
                (9., 3.),
                (9., 10.),
                (5., 14.),
                (19., 14.),
                (15., 10.),
                (15., 3.),
            ]);
            l(12., 14., 12., 22.);
        }
        "check" => path(&[(4., 12.), (9., 17.), (20., 6.)]),
        "pause" => {
            c.fill(Rect::new(x + 5. * d, y + 4. * d, 4. * d, 16. * d), color);
            c.fill(Rect::new(x + 15. * d, y + 4. * d, 4. * d, 16. * d), color);
        }
        _ => {}
    }
}
fn intersect(a: Rect, b: Rect) -> bool {
    a.x < b.right() && a.right() > b.x && a.y < b.bottom() && a.bottom() > b.y
}
impl State {
    fn hit(&mut self, r: Rect, action: Action, tip: impl Into<String>, enabled: bool) {
        if r.w > 0. && r.h > 0. {
            self.hits.push(Hit {
                rect: r,
                action,
                tip: tip.into(),
                enabled,
            });
        }
    }
    fn button(
        &mut self,
        c: &Canvas,
        r: Rect,
        op: &'static str,
        glyph: &str,
        tip: &str,
        on: bool,
        enabled: bool,
    ) {
        let action = Action::Command(op);
        let hovered = self.hover.as_ref() == Some(&action) && enabled;
        let colors = &self.colors;
        if on || hovered {
            c.round(
                r,
                4. * self.scale,
                colors.get(if hovered { "hover" } else { "selected" }),
            );
        }
        let ink = colors.get(if !enabled {
            "faint"
        } else if op == "stop" {
            "danger"
        } else if on {
            "selected-text"
        } else {
            "dim"
        });
        let size = (16. * self.scale).min(r.w).min(r.h);
        icon(
            c,
            glyph,
            Rect::new(r.x + (r.w - size) / 2., r.y + (r.h - size) / 2., size, size),
            ink,
        );
        self.hit(r, action, tip, enabled);
    }
    fn render(&mut self, c: &Canvas, width: i32, height: i32) {
        let dpi = unsafe { GetDpiForWindow(self.hwnd) }.max(96) as f32 / 96.;
        let s = dpi * self.colors.zoom;
        self.scale = s;
        let size = self.prefs.size as f32 * s;
        self.line_height = console_line_height(size);
        self.advance = c
            .layout("MMMMMMMMMM", size, true, 1000., self.line_height)
            .map_or(size * 0.6, |l| paint::text_width(&l) / 10.);
        let f = Rect::new(
            0.,
            self.clip.inset.max(0) as f32,
            if self.clip.width > 0 {
                self.clip.width.min(width) as f32
            } else {
                width as f32
            },
            (height - self.clip.inset - self.clip.bottom).max(0) as f32,
        );
        self.frame = f;
        self.hits.clear();
        self.visible.clear();
        let colors = self.colors.clone();
        // On a shrink, the previous title is still inside the old window
        // region for this paint. Clear it before restricting the card.
        c.clear(colors.get("frame"));
        c.clip(f);
        c.round(f, colors.radius * dpi, colors.get("bg"));
        if f.w < 20. || f.h < 20. {
            c.unclip();
            return;
        }
        self.edits.fonts(s, size);
        self.draw_header(c);
        self.draw_actions(c);
        let action_bottom = self.header.bottom() + ACTION_HEIGHT * s;
        let side = RAIL_WIDTH * s;
        let aside = Rect::new(
            f.x,
            action_bottom,
            side,
            (f.bottom() - action_bottom).max(0.),
        );
        // Snap separators to physical pixels. A one-pixel stroke centered
        // on an integer would spread its color over two dimmer columns.
        let top = aside.y.round();
        c.fill(
            Rect::new(aside.right().round(), top, 1., aside.bottom().round() - top),
            colors.get("line"),
        );
        let (follow, running) = self
            .active()
            .map_or((false, false), |t| (t.follow, t.running()));
        for (i, (op, tip, on)) in [
            ("up", "上一个错误  Shift+F8", false),
            ("down", "下一个错误  F8", false),
            ("wrap", "软换行", self.prefs.wrap),
            ("follow", "滚动到末尾", follow),
            ("print", "打印日志", false),
            ("clear", "清空输出", false),
        ]
        .into_iter()
        .enumerate()
        {
            let r = tool_rect(f.x, self.header.bottom(), s, 0, i + 1);
            if r.bottom() <= aside.bottom() {
                self.button(c, r, op, op, tip, on, self.active.is_some());
            }
        }
        let article = Rect::new(aside.right() + 1., aside.y, f.w - side - 1., aside.h);
        let mut query_rect = Rect::default();
        if self.search_open {
            query_rect = self.draw_search(c, article);
        }
        let top = article.y + if self.search_open { 36. * s } else { 0. };
        self.viewport = Rect::new(
            article.x,
            top,
            article.w,
            (f.bottom() - top - 5. * s).max(0.),
        );
        let input_rect = self.draw_output(c, size, running);
        self.menu_hits = self.hits.len();
        let lookup_rect = if self.menu.is_some() {
            self.draw_menu(c)
        } else {
            self.menu_rect = Rect::default();
            Rect::default()
        };
        if let Some((message, bad, _)) = &self.toast {
            let available = (f.w - 24. * s).max(1. * s);
            let max_w = (f.w * 0.52)
                .min(360. * s)
                .min(available)
                .max((180. * s).min(available));
            let available_text = (max_w - 16. * s).max(1.);
            let layout = notification_layout(message, available_text, |text| {
                c.layout(text, 12. * s, false, available_text, 30. * s)
            });
            let w = (layout.as_ref().map_or(0., paint::text_width).ceil() + 16. * s).min(max_w);
            let rect = Rect::new(
                f.right() - w - 12. * s,
                (f.bottom() - 46. * s).max(f.y + 4. * s),
                w,
                30. * s,
            );
            c.round(rect, 6. * s, colors.get("popup"));
            c.edge(
                rect,
                6. * s,
                colors.get(if *bad { "danger" } else { "popup-edge" }),
            );
            if let Some(layout) = layout {
                c.clip(rect);
                c.draw_layout(&layout, rect.x + 8. * s, rect.y, colors.get("popup-text"));
                c.unclip();
            }
        }
        if let Some(action) = &self.keyboard_focus
            && let Some(hit) = self
                .hits
                .iter()
                .rev()
                .find(|h| &h.action == action && h.enabled)
        {
            c.edge(hit.rect.inset(0.5), 4. * s, colors.get("blue"));
        }
        if self.tip_shown
            && self.menu.is_none()
            && let Some(hit) = self.hit_at(self.mouse.0, self.mouse.1)
            && self.hover.as_ref() == Some(&hit.action)
            && !hit.tip.is_empty()
            && let Some((r, lines)) = tooltip_layout(
                &hit.tip,
                f,
                hit.rect,
                self.mouse.0,
                s,
                &[
                    edit_bounds(query_rect),
                    edit_bounds(input_rect),
                    Rect::new(
                        f.right() - self.clip.right as f32,
                        f.y,
                        self.clip.right as f32,
                        self.header.h,
                    ),
                ],
                |label, w, h| c.layout(label, 12. * s, false, w, h),
            )
        {
            c.round(r, 5. * s, colors.get("popup"));
            c.edge(r, 5. * s, colors.get("popup-edge"));
            c.clip(r);
            c.draw_layout(&lines, r.x + 8. * s, r.y + 4. * s, colors.get("popup-text"));
            c.unclip();
        }
        c.unclip();
        self.edits.place(
            QUERY,
            query_rect,
            self.search_open && !intersect(query_rect, self.menu_rect),
        );
        self.edits.place(
            INPUT,
            input_rect,
            input_rect.w > 0. && !intersect(input_rect, self.menu_rect),
        );
        self.edits.place(LOOKUP, lookup_rect, lookup_rect.w > 0.);
    }
    fn draw_header(&mut self, c: &Canvas) {
        let s = self.scale;
        let f = self.frame;
        let colors = self.colors.clone();
        let h = if self.clip.header > 0 {
            self.clip.header as f32
        } else {
            (36. * s).round()
        };
        let slot = (32. * s).round();
        let strip = (102. * s).round() - 1. + self.clip.right as f32;
        self.header = Rect::new(f.x, f.y, f.w, h);
        c.fill(Rect::new(f.x, (f.y + h).round() - 1., f.w, 1.), colors.get("line"));
        let caption = f.right() - strip;
        let mut x = f.x + 11. * s;
        if f.w > 490. * s || (self.clip.right == 0 && f.w >= 300. * s) {
            c.text(
                "运行",
                Rect::new(x, f.y, 42. * s, h),
                13. * s,
                colors.get("txt"),
                false,
            );
            x += 42. * s;
        }
        let (label, version, path) = self
            .python_target()
            .and_then(|t| t.choices.iter().find(|p| Some(&p.path) == t.py.as_ref()))
            .map_or(
                ("选择解释器".into(), String::new(), String::new()),
                |p| {
                    (
                        python_label(p),
                        p.version
                            .as_ref()
                            .map_or(String::new(), |v| format!("[{v}]")),
                        p.path.to_string_lossy().into_owned(),
                    )
                },
            );
        let label_w = c
            .layout(&label, 12. * s, false, 1000., 25. * s)
            .map_or(100. * s, |l| paint::text_width(&l));
        let version_w = if f.w >= 700. * s {
            c.layout(&version, 12. * s, false, 1000., 25. * s)
                .map_or(0., |l| paint::text_width(&l))
        } else {
            0.
        };
        let python_w = if f.w < 510. * s {
            31. * s
        } else if f.w < 700. * s {
            (label_w + 32. * s).min(145. * s)
        } else {
            (label_w + version_w + 36. * s)
                .min(360. * s)
                .min(f.w * 0.37)
        };
        let py = Rect::new(
            (caption - python_w - 10. * s).max(x),
            f.y + (h - 25. * s) / 2.,
            python_w.min((caption - x - 7. * s).max(24. * s)),
            25. * s,
        );
        if self.hover == Some(Action::Command("python")) {
            c.round(py, 5. * s, colors.get("hover"));
        }
        icon(
            c,
            "python",
            Rect::new(py.x + 7. * s, py.y, 12. * s, py.h),
            colors.get("python"),
        );
        if py.w > 40. * s {
            let vw = version_w;
            c.text(
                &label,
                Rect::new(py.x + 26. * s, py.y, (py.w - 32. * s - vw).max(0.), py.h),
                12. * s,
                colors.get("txt"),
                false,
            );
            if vw > 0. {
                c.text(
                    &version,
                    Rect::new(py.right() - vw - 3. * s, py.y, vw, py.h),
                    12. * s,
                    colors.get("dim"),
                    false,
                );
            }
        }
        self.hit(
            py,
            Action::Command("python"),
            format!("选择 Python 解释器 {path}"),
            self.python_target().is_some(),
        );
        let tabs_end = py.x - 7. * s;
        let available = (tabs_end - x).max(0.);
        let gap = 4. * s;
        // Allow a shortened label, the extension and both actions to fit
        // when several pinned tabs compete for the same header.
        let count = ((available + gap) / (110. * s + gap)).floor().max(1.) as usize;
        let slots = self.tabs.len().clamp(1, count);
        let tab_w = ((available + gap) / slots as f32 - gap).min(180. * s);
        let tab_h = 26. * s;
        if !self.tab_scroll_manual
            && let Some(a) = self.active
        {
            if a < self.tab_offset {
                self.tab_offset = a;
            }
            if a >= self.tab_offset + count {
                self.tab_offset = a + 1 - count;
            }
        }
        let mut tab_hits = Vec::new();
        c.clip(Rect::new(x, f.y, available, h));
        for (i, t) in self.tabs.iter().enumerate().skip(self.tab_offset).take(count) {
            if tabs_end - x < 48. * s {
                break;
            }
            let name = title(&t.req);
            let layout = |label: &str| c.layout(label, 13. * s, false, 4096. * s, tab_h);
            let full = layout(&name);
            let measured = full.as_ref().map_or(0., paint::text_width);
            let pin = t.pinned && tab_w >= 96. * s;
            let padding = if pin { 71. } else { 57. } * s;
            let w = (measured.ceil() + padding).max(80. * s).min(tab_w).min(tabs_end - x);
            let r = Rect::new(x, f.y + (h - tab_h) / 2., w, tab_h);
            let action = Action::Tab(t.id);
            let close_hover = self.hover == Some(Action::Close(t.id));
            let hovered = self.hover.as_ref() == Some(&action) || close_hover;
            if self.active == Some(i) {
                c.round(r, 8. * s, colors.get("tab"));
            } else if hovered {
                c.round(r, 8. * s, colors.get("hover"));
            }
            icon(
                c,
                "python",
                Rect::new(r.x + 10. * s, r.y, 12. * s, r.h),
                colors.get("python"),
            );
            if t.running() || t.code.is_some_and(|v| v != 0) {
                c.circle(
                    r.x + 23. * s,
                    r.y + 5. * s,
                    2.25 * s,
                    colors.get(if t.running() { "green" } else { "danger" }),
                    true,
                    1.,
                );
            }
            let room = w - padding;
            let label = if measured <= room {
                full
            } else {
                compact_tab(&name, |part| {
                    let candidate = layout(part)?;
                    (paint::text_width(&candidate) <= room).then_some(candidate)
                })
            };
            if let Some(label) = label {
                let ink = colors.get(if self.active == Some(i) { "tab-text" } else { "txt" });
                c.draw_layout(&label, r.x + 29. * s, r.y, ink);
            }
            if pin {
                icon(
                    c,
                    "pin",
                    Rect::new(r.right() - 36. * s, r.y + 7. * s, 12. * s, 12. * s),
                    colors.get("dim"),
                );
            }
            tab_hits.push(Hit {
                rect: r,
                action,
                tip: t.req.file.to_string_lossy().into_owned(),
                enabled: true,
            });
            let close = Rect::new(r.right() - 22. * s, r.y + 5. * s, 16. * s, 16. * s);
            if self.active == Some(i) || hovered {
                let cx = close.x + 8. * s;
                let cy = close.y + 8. * s;
                if close_hover {
                    c.circle(cx, cy, 8. * s, colors.get("pressed"), true, 1.);
                }
                let color = colors.get(if close_hover { "txt" } else { "faint" });
                let half = 3.25 * s;
                for dy in [-half, half] {
                    c.line(cx - half, cy - dy, cx + half, cy + dy, color, 1.25 * s);
                }
            }
            tab_hits.push(Hit {
                rect: close,
                action: Action::Close(t.id),
                tip: "关闭标签".into(),
                enabled: true,
            });
            x += w + gap;
        }
        c.unclip();
        self.hits.extend(tab_hits);
        let expanded = self.prefs.expand || self.clip.right > 0;
        for (i, (op, glyph, tip)) in [
            (
                "max",
                if expanded { "restore" } else { "max" },
                if expanded { "还原" } else { "最大化" },
            ),
            (
                "dock",
                "dock",
                if self.prefs.dock {
                    "改为浮动窗口"
                } else {
                    "贴靠 Winc 底部"
                },
            ),
            (
                "hide",
                "hide",
                if self.prefs.dock {
                    "收起 Run  状态栏 Run 图标"
                } else {
                    "最小化 Run  状态栏 Run 图标"
                },
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let r = Rect::new(
                caption + (i as f32 + 0.5) * slot - 0.4375 * slot,
                f.y + (h - 0.875 * slot) / 2.,
                0.875 * slot,
                0.875 * slot,
            );
            self.button(
                c,
                r,
                op,
                glyph,
                tip,
                false,
                op != "dock" || self.prefs.owner,
            );
        }
    }
    fn draw_actions(&mut self, c: &Canvas) {
        let s = self.scale;
        let f = self.frame;
        let y = self.header.bottom();
        let colors = self.colors.clone();
        let bottom = (y + ACTION_HEIGHT * s).round();
        c.fill(Rect::new(f.x, bottom - 1., f.w, 1.), colors.get("line"));
        let running = self.active().is_some_and(Tab::running);
        let stop = if self
            .active()
            .is_some_and(|t| t.state == TaskState::Stopping)
        {
            "强制结束"
        } else {
            "停止  Ctrl+F2"
        };
        self.button(
            c,
            tool_rect(f.x, y, s, 0, 0),
            "rerun",
            "rerun",
            "重新运行  Shift+F10",
            false,
            self.active.is_some(),
        );
        self.button(
            c,
            tool_rect(f.x, y, s, 1, 0),
            "stop",
            "stop",
            stop,
            false,
            running,
        );
        let divider = f.x + (RAIL_WIDTH / 2. + 1.5 * TOOL_STEP) * s;
        c.fill(
            Rect::new(divider.round(), y.round(), 1., bottom - y.round()),
            colors.get("line"),
        );
        self.button(
            c,
            tool_rect(f.x, y, s, 2, 0),
            "more",
            "more",
            "更多操作",
            false,
            self.active.is_some(),
        );
        let mut x = f.x + 91. * s;
        if self.active().is_some_and(|t| t.paused.is_some()) {
            let r = Rect::new(x, y + 5. * s, 135. * s, 24. * s);
            c.text(
                "输出已暂停 · 继续",
                r,
                12. * s,
                colors.get("warning"),
                false,
            );
            self.hit(r, Action::Command("pause"), "继续输出", true);
            x += 140. * s;
        }
        if let Some(t) = self
            .active()
            .filter(|t| t.buffer.base > 0 || t.buffer.budget_trimmed)
        {
            let n = t.buffer.base;
            let text = if t.buffer.budget_trimmed {
                format!("输出达到容量上限，已裁剪早期内容 · 已移除 {n} 行")
            } else {
                format!("已移除最早的 {n} 行 · 上限 {} 行", self.prefs.limit)
            };
            let r = Rect::new(x, y + 5. * s, (f.right() - x - 6. * s).max(0.), 24. * s);
            c.text(&text, r, 12. * s, colors.get("dim"), false);
            self.hit(r, Action::Command("limit"), text, true);
        }
    }
    fn search_count(&self) -> String {
        if self.query.is_empty() {
            String::new()
        } else if self.search_error {
            "无效".into()
        } else if self.matches.is_empty() {
            if self.search_running || self.search_due.is_some() {
                "…".into()
            } else {
                "无匹配".into()
            }
        } else {
            format!("{}/{}", self.match_cursor.map_or(0, |i| i + 1), self.matches.len())
        }
    }
    fn draw_search(&mut self, c: &Canvas, a: Rect) -> Rect {
        let s = self.scale;
        let colors = self.colors.clone();
        let y = a.y + 5. * s;
        let count = c.layout(&self.search_count(), 12. * s, false, 200. * s, 26. * s);
        let count_width = (count.as_ref().map_or(0., paint::text_width).ceil() + 6. * s)
            .max(45. * s);
        let w = (a.w * 0.53)
            .min(460. * s)
            .min(a.w - 95. * s - count_width)
            .max(138. * s);
        let field = Rect::new(a.x + 7. * s, y, w, 26. * s);
        c.round(field, 5. * s, colors.get("bg"));
        c.edge(
            field,
            5. * s,
            colors.get(if self.search_error { "danger" } else { "edge" }),
        );
        icon(
            c,
            "find",
            Rect::new(field.x + 5. * s, y + 5. * s, 16. * s, 16. * s),
            colors.get("dim"),
        );
        let mut x = field.right() - 80. * s;
        for (op, txt, on, tip) in [
            ("erase", "", false, "清空"),
            ("case", "Cc", self.flags.case, "区分大小写  Alt+C"),
            ("word", "W", self.flags.word, "全字匹配  Alt+W"),
            ("regex", ".*", self.flags.regex, "正则表达式  Alt+X"),
        ] {
            let r = Rect::new(x, y + 3. * s, 19. * s, 20. * s);
            if txt.is_empty() {
                self.button(c, r, op, "erase", tip, on, true);
            } else {
                if on || self.hover == Some(Action::Command(op)) {
                    c.round(r, 3. * s, colors.get(if on { "selected" } else { "hover" }));
                }
                c.text(
                    txt,
                    r.inset(2. * s),
                    12. * s,
                    colors.get(if on { "selected-text" } else { "txt" }),
                    false,
                );
                self.hit(r, Action::Command(op), tip, true);
            }
            x += 20. * s;
        }
        let mut x = field.right() + 6. * s;
        if let Some(layout) = count
            && x + count_width <= a.right() - 30. * s
        {
            c.draw_layout(&layout, x, y, colors.get("dim"));
            x += count_width;
        }
        for (op, tip, on) in [
            ("prev", "上一个  Shift+Enter / Shift+F3", false),
            ("next", "下一个  Enter / F3", false),
            ("filter", "仅显示匹配行", self.flags.filter),
            ("export", "导出当前显示的日志", false),
        ] {
            if x + 24. * s <= a.right() - 30. * s {
                self.button(c, Rect::new(x, y, 24. * s, 25. * s), op, op, tip, on, true);
                x += 25. * s;
            }
        }
        self.button(
            c,
            Rect::new(a.right() - 30. * s, y, 24. * s, 25. * s),
            "dismiss",
            "dismiss",
            "关闭查找  Esc",
            false,
            true,
        );
        let x = a.x.round();
        c.fill(
            Rect::new(x, (a.y + 35. * s).round(), a.right() - x, 1.),
            colors.get("line"),
        );
        Rect::new(
            field.x + 24. * s,
            field.y + 3. * s,
            (field.w - 106. * s).max(8.),
            field.h - 6. * s,
        )
    }
    fn draw_output(&mut self, c: &Canvas, size: f32, _running: bool) -> Rect {
        let s = self.scale;
        let v = self.viewport;
        let colors = self.colors.clone();
        self.update_layout();
        let Some(i) = self.active else {
            c.text(
                "打开 Python 文件，按 Ctrl+Shift+F10 运行",
                Rect::new(
                    v.x + 12. * s,
                    v.y + 7. * s,
                    (v.w - 24. * s).max(0.),
                    26. * s,
                ),
                13. * s,
                colors.get("dim"),
                false,
            );
            return Rect::default();
        };
        let count = self.layout.count();
        let horizontal =
            !self.prefs.wrap && self.tabs[i].buffer.max_cells as f32 * self.advance > v.w - 26. * s;
        let bottom = if horizontal { 10. * s } else { 0. };
        let text_area = Rect::new(
            v.x + 9. * s,
            v.y + 1.,
            (v.w - 21. * s).max(0.),
            (v.h - bottom).max(0.),
        );
        self.view_rows = (text_area.h / self.line_height).floor().max(1.) as usize;
        let t = &self.tabs[i];
        let max_left = (t.buffer.max_cells as f32 * self.advance - text_area.w + 8. * s).max(0.);
        let left = if self.prefs.wrap {
            0.
        } else {
            t.left.min(max_left)
        };
        // Reserve a full row *before* computing the last scroll position.
        // A very long prompt or a partially filled final wrap can leave no
        // room for a native EDIT control on the same line.
        let needs_input_row = t.can_type()
            && t.editing
            && t.buffer.partial
            && t.buffer.rows.back().is_some_and(|line| {
                let prepared = self.line_cache.get(line, self.layout.cols);
                let (a, b) = prepared
                    .pieces
                    .last()
                    .copied()
                    .unwrap_or((0, line.text.len()));
                let end = if prepared.plain_ascii {
                    (b - a) as f32 * self.advance
                } else {
                    c.layout(
                        &line.text[a..b],
                        size,
                        true,
                        text_area.w.max(line.cells as f32 * self.advance + 30. * s),
                        self.line_height,
                    )
                    .as_ref()
                    .map_or(f32::INFINITY, paint::text_width)
                };
                !prompt_fits(end - left, text_area.w, self.advance)
            });
        self.extra_row = !t.buffer.partial || needs_input_row;
        let total = count + usize::from(self.extra_row);
        let max_top = total.saturating_sub(self.view_rows);
        if self.tabs[i].follow {
            self.tabs[i].top = max_top;
        }
        let t = &self.tabs[i];
        // A transient viewport size during a toggle must not overwrite a
        // manually chosen scroll position. Clamp the presented position only.
        let top = t.top.min(max_top);
        let select = t.selected();
        let mut caret_rect = Rect::default();
        let mut input = Rect::default();
        c.clip(text_area);
        for display in top..(top + self.view_rows + 1).min(total) {
            let y = text_area.y + (display - top) as f32 * self.line_height;
            let Some((row, segment)) = self.layout.at(display) else {
                if display == count {
                    let p = console_caret(text_area.x, y, self.line_height, s);
                    if t.caret.is_none() {
                        caret_rect = p;
                    }
                    if t.can_type() && t.editing && t.follow {
                        input = Rect::new(text_area.x, y, text_area.w, self.line_height);
                    }
                }
                continue;
            };
            let Some(line) = t.buffer.shared_row(row) else {
                continue;
            };
            let prepared = self.line_cache.get(line, self.layout.cols);
            let (a, b, offset) =
                prepared.visible_part(segment, line.text.len(), left, text_area.w, self.advance);
            let Some(text) = line.text.get(a..b) else {
                continue;
            };
            let x = text_area.x - left + offset;
            let r = Rect::new(
                x,
                y,
                text_area.w.max((b - a) as f32 * self.advance + 30. * s),
                self.line_height,
            );
            let Some(layout) = c.layout(text, size, true, r.w, self.line_height) else {
                continue;
            };
            if t.highlight == Some(row) {
                c.fill(
                    Rect::new(text_area.x, y, text_area.w, self.line_height),
                    colors.get("current"),
                );
            }
            let first_span = line.spans.partition_point(|span| span.end <= a);
            for span in line.spans[first_span..]
                .iter()
                .take_while(|span| span.start < b)
            {
                let start = span.start.max(a);
                let end = span.end.min(b);
                if start < end {
                    c.ink(
                        &layout,
                        text,
                        start - a,
                        end - a,
                        colors.get(&span.ink.name()),
                        false,
                    );
                }
            }
            let mut links = Vec::new();
            let first_link = prepared.links.partition_point(|link| link.end <= a);
            for link in prepared.links[first_link..]
                .iter()
                .take_while(|link| link.start < b)
            {
                let start = link.start.max(a);
                let end = link.end.min(b);
                if start < end {
                    c.ink(&layout, text, start - a, end - a, colors.get("link"), true);
                    let start_x = x + paint::caret(&layout, text, start - a);
                    let end_x = x + paint::caret(&layout, text, end - a);
                    let left = start_x.min(end_x).max(text_area.x);
                    let right = start_x.max(end_x).min(text_area.right());
                    if right > left {
                        let rect = Rect::new(
                            left,
                            y,
                            right - left,
                            self.line_height.min(text_area.bottom() - y),
                        );
                        links.push((rect, link.clone()));
                    }
                }
            }
            let start_match = self
                .matches
                .partition_point(|m| m.row < row || (m.row == row && m.end <= a));
            for (offset, m) in self.matches[start_match..]
                .iter()
                .take_while(|m| m.row == row && m.start < b)
                .enumerate()
            {
                let start = m.start.max(a);
                let end = m.end.min(b);
                if start < end && line.text.get(m.start..m.end).is_some() {
                    let current = self.match_cursor == Some(start_match + offset);
                    c.highlight(
                        &layout,
                        text,
                        start - a,
                        end - a,
                        x,
                        y,
                        self.line_height,
                        colors.get(if current { "hit-here" } else { "hit" }),
                    );
                    c.ink(
                        &layout,
                        text,
                        start - a,
                        end - a,
                        colors.get(if current { "hit-here-text" } else { "hit-text" }),
                        false,
                    );
                }
            }
            if let Some((from, to)) = select
                && row >= from.row
                && row <= to.row
            {
                let start = if row == from.row { from.byte.max(a) } else { a };
                let end = if row == to.row { to.byte.min(b) } else { b };
                if start < end {
                    c.highlight(
                        &layout,
                        text,
                        start - a,
                        end - a,
                        x,
                        y,
                        self.line_height,
                        colors.get("selection"),
                    );
                    c.ink(
                        &layout,
                        text,
                        start - a,
                        end - a,
                        colors.get("selection-text"),
                        false,
                    );
                }
            }
            c.draw_layout(&layout, x, y, colors.get(&line.ink.name()));
            if let Some(pos) = t
                .caret
                .filter(|p| p.row == row && p.byte >= a && p.byte <= b)
            {
                caret_rect = console_caret(
                    x + paint::caret(&layout, text, pos.byte - a),
                    y,
                    self.line_height,
                    s,
                );
            }
            if t.buffer.partial && t.buffer.last_id() == Some(row) && b == line.text.len() {
                let end = x + paint::text_width(&layout);
                if t.caret.is_none() {
                    caret_rect = console_caret(end, y, self.line_height, s);
                }
                if t.can_type() && t.editing && t.follow && !needs_input_row {
                    let ix = end.max(text_area.x).min(text_area.right());
                    input = Rect::new(ix, y, text_area.right() - ix, self.line_height);
                }
            }
            self.visible.push(Visible {
                row,
                source: Arc::downgrade(line),
                start: a,
                end: b,
                rect: r,
                layout,
                links,
            });
        }
        if total == 0 || (!t.buffer.partial && count == 0) {
            caret_rect = console_caret(text_area.x, text_area.y, self.line_height, s);
            if t.can_type() && t.editing {
                input = Rect::new(text_area.x, text_area.y, text_area.w, self.line_height);
            }
        }
        if select.is_none() && input.w == 0. && self.caret_visible && caret_rect.w > 0. {
            c.fill(caret_rect, colors.get("caret"));
        }
        c.unclip();
        self.scrollbar = Rect::new(
            v.right() - 9. * s,
            v.y + 3. * s,
            6. * s,
            (text_area.h - 6. * s).max(0.),
        );
        let thumb_h = (self.scrollbar.h * self.view_rows as f32 / total.max(1) as f32)
            .clamp(12. * s, self.scrollbar.h.max(12. * s));
        let thumb_y = self.scrollbar.y
            + (self.scrollbar.h - thumb_h).max(0.) * top as f32 / max_top.max(1) as f32;
        self.scroll_thumb = Rect::new(self.scrollbar.x, thumb_y, self.scrollbar.w, thumb_h);
        if max_top > 0 {
            c.round(
                self.scroll_thumb,
                3. * s,
                colors.get(if self.hover == Some(Action::Scroll) {
                    "thumb-hover"
                } else {
                    "thumb"
                }),
            );
            self.hits.push(Hit {
                rect: self.scrollbar,
                action: Action::Scroll,
                tip: String::new(),
                enabled: true,
            });
        }
        if self.search_open && !self.matches.is_empty() {
            let mut last = -1.;
            for m in &self.matches {
                let mark = ((m.row.saturating_sub(t.buffer.base) as f32
                    / t.buffer.rows.len().max(1) as f32)
                    * self.scrollbar.h)
                    .round();
                if mark != last {
                    c.fill(
                        Rect::new(v.right() - 3. * s, self.scrollbar.y + mark, 3. * s, 2. * s),
                        colors.get("green"),
                    );
                    last = mark;
                }
            }
        }
        self.hbar = Rect::new(text_area.x, v.bottom() - 7. * s, text_area.w, 5. * s);
        self.hthumb = Rect::default();
        if horizontal {
            let tw = (self.hbar.w * text_area.w / (text_area.w + max_left))
                .max(16. * s)
                .min(self.hbar.w);
            self.hthumb = Rect::new(
                self.hbar.x + (self.hbar.w - tw) * left / max_left.max(1.),
                self.hbar.y,
                tw,
                self.hbar.h,
            );
            c.round(self.hthumb, 2. * s, colors.get("thumb"));
            self.hit(self.hbar, Action::Horizontal, "", true);
        }
        if input.y + input.h > text_area.bottom() {
            input = Rect::default();
        }
        input
    }
    fn menu_items(&self, kind: MenuKind) -> Vec<Item> {
        let mut items = Vec::new();
        match kind {
            MenuKind::Console => {
                items.push(Item::command("清空输出", "clear", ""));
                let mut pause = Item::command(
                    if self.active().is_some_and(|t| t.paused.is_some()) {
                        "继续输出"
                    } else {
                        "暂停输出"
                    },
                    "pause",
                    "",
                );
                pause.enabled = self
                    .active()
                    .is_some_and(|t| t.running() || t.paused.is_some());
                items.push(pause);
            }
            MenuKind::More => {
                if self.selected_text().is_some() {
                    items.push(Item::command("复制选中内容", "copy", "Ctrl+C"));
                }
                items.push(Item::command(
                    "输出保留上限…",
                    "limit",
                    &format!("{} 行", self.prefs.limit),
                ));
                items.push(Item::command("复制当前显示的日志", "copyAll", ""));
                items.push(Item::command("导出当前显示的日志…", "export", ""));
                items.push(Item::command("查找", "find", "Ctrl+F"));
                items.push(Item::command("清空输出", "clear", ""));
                items.push(Item::command(
                    if self.active().is_some_and(|t| t.pinned) {
                        "取消固定标签"
                    } else {
                        "固定标签，重跑时保留"
                    },
                    "pin",
                    "",
                ));
                items.push(Item::command(
                    if self.active().is_some_and(|t| t.follow) {
                        "暂停自动滚动"
                    } else {
                        "滚动到末尾"
                    },
                    if self.active().is_some_and(|t| t.follow) {
                        "scrollPause"
                    } else {
                        "follow"
                    },
                    "",
                ));
                if self.active().is_some_and(Tab::running) {
                    items.push(Item::command("强制终止进程树", "kill", ""));
                }
                items.push(Item::command("运行历史", "history", ""));
                items.push(Item::command("Python 解释器…", "python", ""));
                items.push(Item::command(
                    if self.prefs.dock {
                        "改为浮动窗口"
                    } else {
                        "贴靠 Winc 底部"
                    },
                    "dock",
                    "",
                ));
                items.push(Item::command("增大字号", "fontUp", "Ctrl++"));
                items.push(Item::command("减小字号", "fontDown", "Ctrl+-"));
            }
            MenuKind::Python => {
                if let Some(t) = self.python_target() {
                    let q = self.lookup.trim().to_lowercase();
                    for p in &t.choices {
                        let label = python_label(p);
                        if format!(
                            "{} {} {}",
                            p.path.display(),
                            label,
                            p.version.as_deref().unwrap_or("")
                        )
                        .to_lowercase()
                        .contains(&q)
                        {
                            items.push(Item {
                                title: label,
                                detail: p.path.to_string_lossy().into_owned(),
                                hint: format!(
                                    "{}{}",
                                    if t.py.as_ref() == Some(&p.path) {
                                        "✓ "
                                    } else {
                                        ""
                                    },
                                    p.version.as_deref().unwrap_or("")
                                ),
                                action: Action::Pick(p.path.clone()),
                                enabled: true,
                            });
                        }
                    }
                }
                items.push(Item::command("添加本机解释器…", "browse", ""));
                items.push(Item::command("重新扫描", "refresh", ""));
            }
            MenuKind::History => {
                for (i, h) in self.prefs.history.iter().enumerate() {
                    items.push(Item {
                        title: h
                            .request
                            .file
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned(),
                        detail: h.request.file.to_string_lossy().into_owned(),
                        hint: format!(
                            "{}  {}",
                            history_time(h.at),
                            h.code.map_or("—".into(), |c| c.to_string())
                        ),
                        action: Action::History(i),
                        enabled: true,
                    });
                }
                items.push(Item::command("清除运行历史", "historyClear", ""));
            }
            MenuKind::Confirm(id) => {
                items.push(Item {
                    title: "停止并关闭".into(),
                    detail: String::new(),
                    hint: String::new(),
                    action: Action::Confirm(id),
                    enabled: true,
                });
                items.push(Item::command("取消", "cancel", ""));
            }
            MenuKind::Limit => {}
        }
        items
    }
    fn draw_menu(&mut self, c: &Canvas) -> Rect {
        let Some(menu) = &self.menu else {
            return Rect::default();
        };
        let kind = menu.kind;
        let s = self.scale;
        let f = self.frame;
        let colors = self.colors.clone();
        let items = self.menu_items(kind);
        let w = (match kind {
            MenuKind::Python => 505.,
            MenuKind::History => 462.,
            MenuKind::Limit => 332.,
            MenuKind::More => 276.,
            MenuKind::Confirm(_) => 268.,
            MenuKind::Console => 170.,
        } * s)
            .min(f.w - 12. * s);
        let row = if matches!(kind, MenuKind::Python | MenuKind::History) {
            45. * s
        } else {
            27. * s
        };
        let head = if matches!(
            kind,
            MenuKind::Python | MenuKind::History | MenuKind::Confirm(_)
        ) {
            34. * s
        } else {
            0.
        };
        let h = (if kind == MenuKind::Limit {
            190. * s
        } else {
            head + row * items.len() as f32 + 12. * s
        })
        .min(f.h - 12. * s)
        .max(12. * s);
        let anchor = if kind == MenuKind::Python {
            self.anchor("python")
        } else {
            menu.anchor
        };
        let x = if anchor.x > f.w / 2. {
            anchor.right() - w
        } else {
            anchor.x
        };
        let y = anchor.bottom() + 3. * s;
        let rect = Rect::new(
            x.clamp(f.x + 6. * s, (f.right() - w - 6. * s).max(f.x + 6. * s)),
            y.clamp(f.y + 6. * s, (f.bottom() - h - 6. * s).max(f.y + 6. * s)),
            w,
            h,
        );
        self.menu_rect = rect;
        c.round(rect, 8. * s, colors.get("popup"));
        c.edge(rect, 8. * s, colors.get("popup-edge"));
        let mut lookup = Rect::default();
        c.clip(rect.inset(3. * s));
        if kind == MenuKind::Limit {
            c.text(
                "输出保留上限",
                Rect::new(rect.x + 12. * s, rect.y + 4. * s, w - 24. * s, 25. * s),
                13. * s,
                colors.get("popup-text"),
                false,
            );
            let y = rect.y + 36. * s;
            c.text(
                "每个标签保留",
                Rect::new(rect.x + 12. * s, y, 88. * s, 28. * s),
                12. * s,
                colors.get("popup-text"),
                false,
            );
            let field = Rect::new(rect.x + 105. * s, y, (w - 141. * s).max(50. * s), 28. * s);
            c.round(field, 4. * s, colors.get("bg"));
            c.edge(field, 4. * s, colors.get("blue"));
            lookup = field.inset(4. * s);
            c.text(
                "行",
                Rect::new(field.right() + 5. * s, y, 20. * s, 28. * s),
                12. * s,
                colors.get("txt"),
                false,
            );
            for (i, (label, n)) in [
                ("1 千", 1000),
                ("1 万", 10000),
                ("10 万", 100000),
                ("50 万", 500000),
            ]
            .into_iter()
            .enumerate()
            {
                let q = Rect::new(
                    rect.x + 10. * s + i as f32 * (w - 20. * s) / 4.,
                    y + 36. * s,
                    (w - 28. * s) / 4.,
                    25. * s,
                );
                c.edge(q, 4. * s, colors.get("edge"));
                c.text(
                    label,
                    q.inset(4. * s),
                    12. * s,
                    colors.get("popup-text"),
                    false,
                );
                self.hit(q, Action::Limit(n), "", true);
            }
            let valid = self
                .lookup
                .parse::<u64>()
                .ok()
                .filter(|n| crate::settings::valid_limit(*n));
            let cut = valid.map_or(0, |n| {
                self.tabs
                    .iter()
                    .map(|t| t.buffer.rows.len().saturating_sub(n as usize))
                    .sum::<usize>()
            });
            let msg = if valid.is_none() {
                "请输入 1 到 1,000,000 之间的整数。".into()
            } else if cut > 0 {
                format!("应用后移除最早的共 {cut} 行。")
            } else {
                "超出上限时移除最早的行。".into()
            };
            c.text(
                &msg,
                Rect::new(rect.x + 12. * s, y + 65. * s, w - 24. * s, 24. * s),
                12. * s,
                colors.get(if cut > 0 || valid.is_none() {
                    "warning"
                } else {
                    "popup-dim"
                }),
                false,
            );
            for (j, (label, op, enabled)) in [
                ("取消", "cancel", true),
                ("应用", "applyLimit", valid.is_some()),
            ]
            .into_iter()
            .enumerate()
            {
                let r = Rect::new(
                    rect.right() - (130. - j as f32 * 60.) * s,
                    rect.bottom() - 33. * s,
                    56. * s,
                    25. * s,
                );
                c.round(
                    r,
                    4. * s,
                    colors.get(if op == "applyLimit" && enabled {
                        "blue"
                    } else {
                        "hover"
                    }),
                );
                c.text(
                    label,
                    r.inset(6. * s),
                    12. * s,
                    colors.get(if enabled { "txt" } else { "faint" }),
                    false,
                );
                self.hit(r, Action::Command(op), "", enabled);
            }
        } else {
            if kind == MenuKind::Python {
                let field = Rect::new(rect.x + 6. * s, rect.y + 5. * s, w - 12. * s, 26. * s);
                c.round(field, 4. * s, colors.get("bg"));
                c.edge(field, 4. * s, colors.get("blue"));
                lookup = field.inset(3. * s);
            }
            if kind == MenuKind::History {
                c.text(
                    "运行历史 · 点击重新运行",
                    Rect::new(rect.x + 10. * s, rect.y + 4. * s, w - 20. * s, 28. * s),
                    12. * s,
                    colors.get("popup-dim"),
                    false,
                );
            }
            if let MenuKind::Confirm(id) = kind {
                let label = self
                    .tabs
                    .iter()
                    .find(|t| t.id == id)
                    .map_or("停止并关闭？".into(), |t| {
                        format!("停止并关闭 {}？", title(&t.req))
                    });
                c.text(
                    &label,
                    Rect::new(rect.x + 10. * s, rect.y + 4. * s, w - 20. * s, 28. * s),
                    12. * s,
                    colors.get("popup-dim"),
                    false,
                );
            }
            let rows = ((h - head - 10. * s) / row).floor().max(1.) as usize;
            let (offset, selected) = {
                let m = self.menu.as_mut().unwrap();
                m.offset = m.offset.min(items.len().saturating_sub(rows));
                (m.offset, m.selected)
            };
            for (j, item) in items.into_iter().enumerate().skip(offset).take(rows) {
                let r = Rect::new(
                    rect.x + 5. * s,
                    rect.y + head + 5. * s + (j - offset) as f32 * row,
                    w - 10. * s,
                    row - 2. * s,
                );
                if self.hover.as_ref() == Some(&item.action)
                    || (kind == MenuKind::Python && j == selected)
                {
                    c.round(r, 4. * s, colors.get("menu-focus"));
                }
                let text_color = colors.get(if item.enabled { "popup-text" } else { "faint" });
                let is_py = matches!(item.action, Action::Pick(_));
                if is_py {
                    icon(
                        c,
                        "python",
                        Rect::new(r.x + 8. * s, r.y + 6. * s, 12. * s, 18. * s),
                        colors.get("python"),
                    );
                }
                let x = r.x + if is_py { 29. * s } else { 8. * s };
                let hint_w = (item.hint.chars().count() as f32 * 6.6 * s).min(r.w * 0.4);
                c.text(
                    &item.title,
                    Rect::new(
                        x,
                        r.y + if item.detail.is_empty() { 0. } else { 3. * s },
                        r.right() - x - hint_w - 8. * s,
                        if item.detail.is_empty() { r.h } else { 20. * s },
                    ),
                    12. * s,
                    text_color,
                    false,
                );
                if !item.detail.is_empty() {
                    c.text(
                        &item.detail,
                        Rect::new(x, r.y + 21. * s, r.right() - x - 6. * s, 20. * s),
                        11. * s,
                        colors.get("popup-dim"),
                        false,
                    );
                }
                c.text(
                    &item.hint,
                    Rect::new(r.right() - hint_w - 7. * s, r.y, hint_w, r.h.min(24. * s)),
                    11. * s,
                    colors.get("popup-dim"),
                    false,
                );
                self.hit(r, item.action, item.detail, item.enabled);
            }
        }
        c.unclip();
        lookup
    }
}

impl State {
    fn hit_at(&self, x: f32, y: f32) -> Option<&Hit> {
        if self.menu.is_some() && self.menu_rect.contains(x, y) {
            self.hits[self.menu_hits.min(self.hits.len())..]
                .iter()
                .rev()
                .find(|h| h.rect.contains(x, y))
        } else {
            self.hits[..self.menu_hits.min(self.hits.len())]
                .iter()
                .rev()
                .find(|h| h.rect.contains(x, y))
        }
    }
    fn position_at(&self, x: f32, y: f32) -> Option<Position> {
        let t = self.active()?;
        let v = self
            .visible
            .iter()
            .find(|r| y >= r.rect.y && y < r.rect.bottom())
            .or_else(|| {
                if y < self.viewport.y {
                    self.visible.first()
                } else {
                    self.visible.last()
                }
            })?;
        let text = v.text(t.output())?;
        let byte = v.start + paint::hit(&v.layout, text, x - v.rect.x, y - v.rect.y);
        Some(Position { row: v.row, byte })
    }
    fn link_at(&self, x: f32, y: f32) -> Option<&console::Link> {
        if !self.viewport.contains(x, y)
            || self.hit_at(x, y).is_some()
            || (self.menu.is_some() && self.menu_rect.contains(x, y))
        {
            return None;
        }
        let buffer = self.active()?.output();
        self.visible
            .iter()
            .filter(|row| row.rect.y <= y && y < row.rect.bottom() && row.text(buffer).is_some())
            .flat_map(|row| &row.links)
            .find(|(rect, _)| rect.contains(x, y))
            .map(|(_, link)| link.as_ref())
    }
    fn resize_edge(&self, x: f32, y: f32) -> Option<(&'static str, windows_sys::core::PCWSTR)> {
        if self.prefs.dock || self.prefs.expand || self.menu.is_some() {
            return None;
        }
        let f = self.frame;
        let edge = 7. * self.scale;
        Some(match (
            y < f.y + edge,
            y > f.bottom() - edge,
            x < f.x + edge,
            x > f.right() - edge,
        ) {
            (true, _, true, _) => ("nw", IDC_SIZENWSE),
            (true, _, _, true) => ("ne", IDC_SIZENESW),
            (_, true, true, _) => ("sw", IDC_SIZENESW),
            (_, true, _, true) => ("se", IDC_SIZENWSE),
            (true, _, _, _) => ("n", IDC_SIZENS),
            (_, true, _, _) => ("s", IDC_SIZENS),
            (_, _, true, _) => ("w", IDC_SIZEWE),
            (_, _, _, true) => ("e", IDC_SIZEWE),
            _ => return None,
        })
    }
    fn cursor_at(&self, x: f32, y: f32) -> windows_sys::core::PCWSTR {
        if let Some((_, cursor)) = self.resize_edge(x, y) {
            return cursor;
        }
        if self.viewport.contains(x, y)
            && self.hit_at(x, y).is_none()
            && !(self.menu.is_some() && self.menu_rect.contains(x, y))
        {
            if self.drag.is_none() && self.link_at(x, y).is_some() {
                IDC_HAND
            } else {
                IDC_IBEAM
            }
        } else {
            IDC_ARROW
        }
    }
    fn max_top(&self) -> usize {
        (self.layout.count() + usize::from(self.extra_row)).saturating_sub(self.view_rows)
    }
    fn scroll(&mut self, delta: isize) {
        let max = self.max_top();
        if let Some(t) = self.active_mut() {
            t.top = t.top.min(max).saturating_add_signed(delta).min(max);
            t.follow = t.top >= max;
        }
        self.redraw();
    }
    fn horizontal(&mut self, delta: f32) {
        let max = self.active().map_or(0., |t| {
            (t.buffer.max_cells as f32 * self.advance - self.viewport.w + 25. * self.scale).max(0.)
        });
        if let Some(t) = self.active_mut() {
            t.left = (t.left.min(max) + delta).clamp(0., max);
        }
        self.redraw();
    }
    fn mouse_move(&mut self, x: f32, y: f32) {
        self.mouse = (x, y);
        let hover = self.hit_at(x, y).map(|h| h.action.clone());
        if self.hover != hover {
            self.hover = hover;
            self.hover_at = Instant::now();
            self.tip_shown = false;
            self.redraw();
        }
        if let Some((initial, top)) = self.scroll_drag {
            let max = self.max_top();
            let movement = ((y - initial) * max as f32
                / (self.scrollbar.h - self.scroll_thumb.h).max(1.))
            .round() as isize;
            if let Some(t) = self.active_mut() {
                t.top = top.saturating_add_signed(movement).min(max);
                t.follow = t.top == max;
            }
            self.redraw();
            return;
        }
        if let Some((initial, left)) = self.h_drag {
            let max = self.active().map_or(0., |t| {
                (t.buffer.max_cells as f32 * self.advance - self.viewport.w + 25. * self.scale)
                    .max(0.)
            });
            let next = left + (x - initial) * max / (self.hbar.w - self.hthumb.w).max(1.);
            if let Some(t) = self.active_mut() {
                t.left = next.clamp(0., max);
            }
            self.redraw();
            return;
        }
        if let Some(a) = self.drag {
            if y < self.viewport.y {
                self.scroll(-2);
            } else if y > self.viewport.bottom() {
                self.scroll(2);
            }
            if let Some(b) = self.position_at(x, y)
                && let Some(t) = self.active_mut()
                && let Some(a) = valid_position(t.output(), a)
            {
                t.selection = Some((a, b));
                t.caret = Some(b);
                t.follow = false;
            }
            self.redraw();
        }
    }
    fn mouse_down(&mut self, x: f32, y: f32) {
        self.mouse = (x, y);
        self.tip_shown = false;
        self.keyboard_focus = None;
        self.dismiss_outside(x, y);
        if let Some((direction, _)) = self.resize_edge(x, y) {
            self.emit(json!({"op":"resize","text":direction}));
            return;
        }
        if let Some(hit) = self.hit_at(x, y).cloned() {
            if !hit.enabled {
                return;
            }
            match hit.action {
                Action::Scroll => {
                    if !self.scroll_thumb.contains(x, y) {
                        let direction = if y < self.scroll_thumb.y { -1 } else { 1 };
                        self.scroll(direction * self.view_rows as isize);
                    }
                    let max = self.max_top();
                    let top = self.active().map_or(0, |t| t.top.min(max));
                    self.scroll_drag = Some((y, top));
                    unsafe {
                        SetCapture(self.hwnd);
                    }
                }
                Action::Horizontal => {
                    let left = self.active().map_or(0., |t| {
                        t.left.min(
                            (t.buffer.max_cells as f32 * self.advance - self.viewport.w
                                + 25. * self.scale)
                                .max(0.),
                        )
                    });
                    self.h_drag = Some((x, left));
                    unsafe {
                        SetCapture(self.hwnd);
                    }
                }
                _ => self.action(hit.action),
            }
            return;
        }
        if self.menu.is_some() && self.menu_rect.contains(x, y) {
            return;
        }
        if self.viewport.contains(x, y) {
            self.focus();
            if let Some(p) = self.position_at(x, y) {
                let extend = down(VK_SHIFT);
                if let Some(t) = self.active_mut() {
                    let anchor = if extend {
                        t.selection.map(|s| s.0).or(t.caret).unwrap_or(p)
                    } else {
                        p
                    };
                    t.caret = Some(p);
                    t.selection = Some((anchor, p));
                    t.editing = false;
                    self.drag = Some(anchor);
                }
                unsafe {
                    SetCapture(self.hwnd);
                }
                self.caret_visible = true;
                self.blink = Instant::now();
                self.redraw();
            } else {
                if self.visible.is_empty() {
                    self.input_focus();
                }
                self.redraw();
            }
            return;
        }
        if !self.prefs.dock && self.header.contains(x, y) {
            self.op("drag");
        }
    }
    fn mouse_up(&mut self, x: f32, y: f32) {
        if self.drag.take().is_some() {
            let p = self.position_at(x, y);
            if let Some(pos) = p {
                let selected = self.active().is_some_and(|t| t.selected().is_some());
                if !selected {
                    if let Some(l) = self.link_at(x, y).cloned() {
                        self.action(Action::Link(l.target, l.line));
                    } else if self.active().is_some_and(|t| {
                        t.can_type()
                            && t.buffer.last_id() == Some(pos.row)
                            && t.buffer
                                .row(pos.row)
                                .is_some_and(|r| pos.byte == r.text.len())
                    }) {
                        self.input_focus();
                    }
                }
            }
        }
        self.scroll_drag = None;
        self.h_drag = None;
        unsafe {
            if GetCapture() == self.hwnd {
                ReleaseCapture();
            }
        }
        self.redraw();
    }
    fn double_click(&mut self, x: f32, y: f32) {
        if self.header.contains(x, y) && self.hit_at(x, y).is_none() {
            self.op("max");
            return;
        }
        if let Some(p) = self.position_at(x, y)
            && let Some(t) = self.active_mut()
        {
            if let Some(line) = t.buffer.row(p.row) {
                let text = &line.text;
                let (start, end) = text
                    .split_word_bound_indices()
                    .find(|(i, s)| *i <= p.byte && p.byte < *i + s.len())
                    .map_or((p.byte, p.byte), |(i, s)| (i, i + s.len()));
                t.selection = Some((
                    Position {
                        row: p.row,
                        byte: start,
                    },
                    Position {
                        row: p.row,
                        byte: end,
                    },
                ));
                t.caret = Some(Position {
                    row: p.row,
                    byte: end,
                });
            }
            self.drag = None;
            unsafe {
                ReleaseCapture();
            }
            self.redraw();
        }
    }
    fn right_click(&mut self, x: f32, y: f32) {
        if self.menu.is_some() && self.menu_rect.contains(x, y) {
            return;
        }
        if let Some(Hit {
            action: Action::Tab(id),
            ..
        }) = self.hit_at(x, y).cloned()
        {
            if let Some(i) = self.tabs.iter().position(|t| t.id == id) {
                self.select(i);
            }
        }
        if self.active.is_some() && (self.viewport.contains(x, y) || self.header.contains(x, y)) {
            self.open_menu(MenuKind::Console, Rect::new(x, y, 1., 1.));
            self.redraw();
        }
    }
    fn wheel(&mut self, delta: i16, x: f32, y: f32, horizontal: bool) {
        let steps = (delta as isize / 120).clamp(-10, 10);
        let steps = if steps == 0 {
            if delta > 0 { 1 } else { -1 }
        } else {
            steps
        };
        if self.menu.is_some() && self.menu_rect.contains(x, y) {
            let len = self.menu_items(self.menu.as_ref().unwrap().kind).len();
            let menu = self.menu.as_mut().unwrap();
            menu.offset = menu
                .offset
                .saturating_add_signed(-steps * 3)
                .min(len.saturating_sub(1));
            self.redraw();
            return;
        }
        if down(VK_CONTROL) {
            self.set_font(if steps > 0 { 1 } else { -1 });
            self.redraw();
            return;
        }
        if self.header.contains(x, y) {
            self.tab_scroll_manual = true;
            self.tab_offset = self
                .tab_offset
                .saturating_add_signed(-steps)
                .min(self.tabs.len().saturating_sub(1));
            self.redraw();
            return;
        }
        if horizontal || down(VK_SHIFT) {
            self.horizontal(steps as f32 * 35. * self.scale);
        } else {
            self.scroll(-steps * 3);
        }
    }
    fn navigate(&mut self, key: u16, shift: bool, ctrl: bool) {
        let Some(t) = self.active() else { return };
        let Some(last) = t.buffer.last_id() else {
            return;
        };
        let current = t.caret.unwrap_or(Position {
            row: last,
            byte: t.buffer.row(last).unwrap().text.len(),
        });
        let mut p = current;
        let first = t.buffer.base;
        let line = t
            .buffer
            .row(p.row)
            .unwrap_or_else(|| t.buffer.rows.front().unwrap());
        let text = &line.text;
        p.byte = p.byte.min(text.len());
        while !text.is_char_boundary(p.byte) {
            p.byte -= 1;
        }
        match key {
            VK_LEFT => {
                if p.byte > 0 {
                    p.byte = text[..p.byte.min(text.len())]
                        .grapheme_indices(true)
                        .next_back()
                        .map_or(0, |(i, _)| i);
                } else if p.row > first {
                    p.row -= 1;
                    p.byte = t.buffer.row(p.row).unwrap().text.len();
                }
            }
            VK_RIGHT => {
                if p.byte < text.len() {
                    p.byte += text[p.byte..].graphemes(true).next().map_or(0, |s| s.len());
                } else if p.row < last {
                    p.row += 1;
                    p.byte = 0;
                }
            }
            VK_UP | VK_DOWN | VK_PRIOR | VK_NEXT => {
                let delta = match key {
                    VK_UP => -1,
                    VK_DOWN => 1,
                    VK_PRIOR => -(self.view_rows as isize),
                    _ => self.view_rows as isize,
                };
                p.row = p.row.saturating_add_signed(delta).clamp(first, last);
                let s = &t.buffer.row(p.row).unwrap().text;
                p.byte = p.byte.min(s.len());
                while !s.is_char_boundary(p.byte) {
                    p.byte -= 1;
                }
            }
            VK_HOME => {
                if ctrl {
                    p.row = first;
                }
                p.byte = 0;
            }
            VK_END => {
                if ctrl {
                    p.row = last;
                }
                p.byte = t.buffer.row(p.row).unwrap().text.len();
            }
            _ => return,
        }
        if let Some(t) = self.active_mut() {
            t.caret = Some(p);
            t.follow = false;
            t.selection = if shift {
                Some((t.selection.map_or(current, |s| s.0), p))
            } else {
                None
            };
        }
        self.reveal_position(p.row, p.byte, p.byte);
        self.caret_visible = true;
        self.blink = Instant::now();
        self.redraw();
    }
    fn key(&mut self, id: usize, key: u16) -> bool {
        let ctrl = down(VK_CONTROL);
        let shift = down(VK_SHIFT);
        let alt = down(VK_MENU);
        if key == VK_TAB {
            let slice = if self.menu.is_some() {
                &self.hits[self.menu_hits.min(self.hits.len())..]
            } else {
                &self.hits[..self.menu_hits.min(self.hits.len())]
            };
            let actions = slice
                .iter()
                .filter(|h| h.enabled && !matches!(h.action, Action::Scroll | Action::Horizontal))
                .map(|h| h.action.clone())
                .collect::<Vec<_>>();
            if !actions.is_empty() {
                let index = self
                    .keyboard_focus
                    .as_ref()
                    .and_then(|a| actions.iter().position(|v| v == a))
                    .map_or(if shift { actions.len() - 1 } else { 0 }, |i| {
                        (i as isize + if shift { -1 } else { 1 }).rem_euclid(actions.len() as isize)
                            as usize
                    });
                self.keyboard_focus = Some(actions[index].clone());
                self.focus();
                self.redraw();
            }
            return true;
        }
        if id == 0
            && [VK_RETURN, VK_SPACE].contains(&key)
            && let Some(action) = self.keyboard_focus.take()
        {
            self.action(action);
            return true;
        }
        if alt && key == b'4' as u16 {
            self.op("toggle");
            return true;
        }
        if alt && key == b'I' as u16 {
            self.input_focus();
            self.redraw();
            return true;
        }
        if key == VK_ESCAPE {
            if self.menu.is_some() {
                self.close_menu();
                self.focus();
            } else if self.search_open {
                self.dismiss_search();
            } else {
                if let Some(t) = self.active_mut() {
                    t.editing = false;
                }
                self.focus();
            }
            self.redraw();
            return true;
        }
        if self.search_open && matches!(id, 0 | QUERY) && self.menu.is_none()
            && alt && !ctrl && !shift && let Some(op) = search_toggle(key)
        {
            self.command(op);
            self.redraw();
            return true;
        }
        if ctrl && !alt && key == b'F' as u16 {
            self.close_menu();
            self.open_search();
            self.redraw();
            return true;
        }
        if key == VK_F3 || (id == QUERY && key == VK_RETURN) {
            if !self.search_open {
                self.open_search();
            } else {
                self.step(if shift { -1 } else { 1 });
            }
            self.redraw();
            return true;
        }
        if key == VK_F10 && shift {
            self.action(Action::Command("rerun"));
            return true;
        }
        if ctrl && key == VK_F2 {
            self.action(Action::Command("stop"));
            return true;
        }
        if key == VK_F8 {
            self.go_error(if shift { -1 } else { 1 });
            self.redraw();
            return true;
        }
        if ctrl && key == b'W' as u16 {
            if let Some(id) = self.active().map(|t| t.id) {
                self.close_tab(id);
            }
            self.redraw();
            return true;
        }
        if ctrl && [VK_ADD, VK_SUBTRACT, VK_OEM_PLUS, VK_OEM_MINUS, b'0' as u16].contains(&key) {
            self.set_font(if key == b'0' as u16 {
                0
            } else if key == VK_SUBTRACT || key == VK_OEM_MINUS {
                -1
            } else {
                1
            });
            self.redraw();
            return true;
        }
        if id == LOOKUP {
            if key == VK_RETURN {
                if self
                    .menu
                    .as_ref()
                    .is_some_and(|m| m.kind == MenuKind::Limit)
                {
                    self.command("applyLimit");
                } else if let Some(m) = &self.menu {
                    let item = self.menu_items(m.kind).into_iter().nth(m.selected);
                    if let Some(item) = item.filter(|x| x.enabled) {
                        self.action(item.action);
                    }
                }
                self.redraw();
                return true;
            }
            if [VK_UP, VK_DOWN].contains(&key)
                && self
                    .menu
                    .as_ref()
                    .is_some_and(|m| m.kind == MenuKind::Python)
            {
                let count = self.menu_items(MenuKind::Python).len().max(1);
                let m = self.menu.as_mut().unwrap();
                m.selected = (m.selected as isize + if key == VK_UP { -1 } else { 1 })
                    .rem_euclid(count as isize) as usize;
                let rows = ((self.menu_rect.h - 44. * self.scale) / (45. * self.scale))
                    .floor()
                    .max(1.) as usize;
                if m.selected < m.offset {
                    m.offset = m.selected;
                } else if m.selected >= m.offset + rows {
                    m.offset = m.selected + 1 - rows;
                }
                self.redraw();
                return true;
            }
        }
        if id == INPUT && key == VK_RETURN {
            self.send_input();
            self.redraw();
            return true;
        }
        if id == INPUT && ctrl && key == b'Z' as u16 && self.edits.text(INPUT).is_empty() {
            self.command("eof");
            self.redraw();
            return true;
        }
        if id != 0 {
            return false;
        }
        if ctrl && key == b'A' as u16 {
            if let Some(t) = self.active_mut() {
                if let Some(last) = t.buffer.last_id() {
                    t.selection = Some((
                        Position {
                            row: t.buffer.base,
                            byte: 0,
                        },
                        Position {
                            row: last,
                            byte: t.buffer.row(last).unwrap().text.len(),
                        },
                    ));
                }
            }
            self.redraw();
            return true;
        }
        if ctrl && key == b'C' as u16 {
            if let Some(s) = self.selected_text() {
                self.copy(s);
            } else {
                self.stop();
            }
            self.redraw();
            return true;
        }
        if (ctrl && key == b'V' as u16) || (shift && key == VK_INSERT) {
            if self.active().is_some_and(Tab::can_type) {
                self.input_focus();
                unsafe {
                    SendMessageW(self.edits.input, WM_PASTE, 0, 0);
                }
                self.redraw();
            }
            return true;
        }
        if ctrl && key == b'Z' as u16 && self.active().is_some_and(Tab::can_type) {
            self.command("eof");
            self.redraw();
            return true;
        }
        if ctrl && key == VK_END {
            self.command("follow");
            self.redraw();
            return true;
        }
        if key == VK_RETURN {
            if let Some(row) = self.active().and_then(|t| t.highlight) {
                if let Some(link) = self
                    .active()
                    .and_then(|t| t.buffer.row(row))
                    .and_then(|r| console::links(&r.text).into_iter().find(|l| l.line > 0))
                {
                    self.action(Action::Link(link.target, link.line));
                    return true;
                }
            }
            if self.active().is_some_and(Tab::can_type) {
                self.send_input();
                self.redraw();
            }
            return true;
        }
        if [
            VK_LEFT, VK_RIGHT, VK_UP, VK_DOWN, VK_HOME, VK_END, VK_PRIOR, VK_NEXT,
        ]
        .contains(&key)
        {
            self.navigate(key, shift, ctrl);
            return true;
        }
        false
    }
    fn changed(&mut self, id: usize) {
        match id {
            QUERY => {
                let q = self.edits.text(QUERY);
                if q != self.query {
                    self.query = q;
                    self.reset_search(true);
                }
            }
            INPUT => {
                let draft = self.edits.text(INPUT);
                if let Some(t) = self.active_mut() {
                    t.draft = draft;
                }
            }
            LOOKUP => {
                self.lookup = self.edits.text(LOOKUP);
                if let Some(m) = &mut self.menu {
                    m.offset = 0;
                    m.selected = 0;
                }
            }
            _ => {}
        }
        self.redraw();
    }
    fn timer(&mut self) {
        let now = Instant::now();
        self.check_menu_click();
        self.start_search();
        if self
            .toast
            .as_ref()
            .is_some_and(|(_, _, at)| now.duration_since(*at) > Duration::from_millis(3200))
        {
            self.toast = None;
            self.redraw();
        }
        if self.hover.is_some()
            && !self.tip_shown
            && self.menu.is_none()
            && now.duration_since(self.hover_at) > Duration::from_millis(650)
        {
            self.tip_shown = true;
            self.redraw();
        }
        if unsafe { GetFocus() } == self.hwnd
            && now.duration_since(self.blink) > Duration::from_millis(530)
        {
            self.caret_visible = !self.caret_visible;
            self.blink = now;
            self.redraw();
        }
    }
    // During a captured divider drag, a short, static log has only two
    // moving parts. The title and its contents move together, while the
    // bottom corners stay put. Only extend the blank rows between them.
    // A live prompt, scrolling or a change in available rows needs layout.
    fn divider_bands(&self, width: i32, height: i32) -> Option<(i32, i32)> {
        if self.frame.w != width as f32
            || self.frame.bottom() != height as f32
            || self.search_open
            || self.menu.is_some()
            || self.toast.is_some()
            || self.tip_shown
            || self.active().is_some_and(|t| t.running() || t.editing || self.hthumb.w > 0.)
        {
            return None;
        }
        // Keep the six toolbar slots and all log rows above the stretch.
        let rows = (self.layout.count() as f32 + 2.) * self.line_height;
        let toolbar = (6. + 6. * TOOL_STEP + TOOL_SIZE - ACTION_HEIGHT) * self.scale;
        let content = (self.viewport.y - self.frame.y + rows.max(toolbar)).ceil() as i32;
        let radius = self.colors.radius * self.scale / self.colors.zoom;
        let bottom = (radius + 8. * self.scale).ceil() as i32;
        let available = height - (self.frame.y as i32).max(self.clip.inset) - bottom;
        (content < available).then_some((content, bottom))
    }
    // The title grows by four units as it approaches the system buttons.
    // Its controls need a fresh layout, but the flat part of the console
    // and the bottom corners remain unchanged. Include both the cached
    // and last presented titles, which may differ after a divider replay.
    fn resize_replay(&self, w: i32, h: i32, previous: i32, divider: bool) -> Replay {
        let Some((content, bottom)) = self.divider_bands(w, h) else {
            return Replay::Bitmap;
        };
        if previous + content >= h - bottom {
            return Replay::Bitmap;
        }
        if divider {
            return Replay::divider(previous, self.clip.inset, content);
        }
        let top = previous.max(self.frame.y as i32).max(self.clip.inset);
        let end = top + content + (4. * self.scale).ceil() as i32 + 2;
        // Keep the D2D target size stable across small changes in height.
        let rows = (end + 63) / 64 * 64;
        if rows < h - bottom {
            Replay::Top { bottom: rows }
        } else {
            Replay::Bitmap
        }
    }
    fn replay_divider(&self, dc: HDC, src: HDC, width: i32, height: i32) -> bool {
        let Some((content, bottom)) = self.divider_bands(width, height) else {
            return false;
        };
        let from = self.frame.y as i32;
        let to = self.clip.inset;
        let end = height - bottom;
        unsafe {
            let mut dirty = RECT::default();
            if GetClipBox(dc, &mut dirty) == 0 {
                return false;
            }
            // BeginPaint clips this fill to the strip leaving the viewport.
            // Keep the same background outside the card as a full redraw.
            if to > dirty.top {
                let rect = RECT { left: 0, top: dirty.top, right: width, bottom: to };
                let color = SetDCBrushColor(dc, colorref(self.colors.get("frame")));
                FillRect(dc, &rect, GetStockObject(DC_BRUSH) as HBRUSH);
                SetDCBrushColor(dc, color);
            }
            // Only fill the rows vacated by the content. A system repaint
            // may request a wider band, including the fixed lower corners.
            let gap = end.min(dirty.bottom) - to - content;
            BitBlt(dc, 0, to, width, content, src, 0, from, SRCCOPY) != 0
                && (gap <= 0 || StretchBlt(dc, 0, to + content, width, gap,
                    src, 0, from + content, width, 1, SRCCOPY) != 0)
                && (dirty.bottom <= end || BitBlt(dc, 0, end, width, bottom, src, 0, end, SRCCOPY) != 0)
        }
    }
    fn paint(&mut self, dc: HDC, printing: bool) {
        let mut r = RECT::default();
        unsafe {
            GetClientRect(self.hwnd, &mut r);
        }
        if r.right <= 0 || r.bottom <= 0 {
            return;
        }
        if !printing
            && let Some(mode) = self.replay_frame
            && let Some(frame) = self.renderer.as_ref()
                .and_then(|renderer| renderer.cached([r.right as u32, r.bottom as u32]))
            && match mode {
                Replay::Bitmap | Replay::Top { .. } => frame.present(dc),
                Replay::Divider { .. } => self.replay_divider(dc, frame.dc(), r.right, r.bottom),
            }
        {
            return;
        }
        let Some(mut renderer) = self.renderer.take() else {
            return;
        };
        let result = if printing {
            renderer.print(dc, r.right, r.bottom, |c| self.render(c, r.right, r.bottom))
        } else {
            renderer.draw(dc, r.right as u32, r.bottom as u32, |c| {
                self.render(c, r.right, r.bottom)
            })
        };
        self.renderer = Some(renderer);
        if result.is_err() && !printing {
            self.redraw();
        }
    }
}

unsafe extern "system" fn edit_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        match msg {
            WM_KILLFOCUS if mouse_buttons() != 0 && outside_run(GetParent(hwnd)) => {
                PostMessageW(GetParent(hwnd), DISMISS_MENU, 0, 0);
            }
            WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_RBUTTONDOWN if id != LOOKUP => {
                SendMessageW(GetParent(hwnd), DISMISS_MENU, 0, 0);
            }
            WM_KEYDOWN if wp == b'A' as usize && down(VK_CONTROL) && !down(VK_MENU) => {
                // Plain Win32 EDIT controls do not consistently handle Ctrl+A.
                SendMessageW(hwnd, EM_SETSEL, 0, -1);
                return 0;
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                if SendMessageW(GetParent(hwnd), EDIT_KEY, id, wp as LPARAM) != 0 {
                    return 0;
                }
            }
            WM_CHAR if matches!(wp, 1 | 6 | 13 | 27) => return 0,
            WM_SYSCHAR if id == QUERY && search_syschar(wp) => return 0,
            WM_GETDLGCODE => {
                return DLGC_WANTALLKEYS as LRESULT | DefSubclassProc(hwnd, msg, wp, lp);
            }
            WM_NCDESTROY => {
                RemoveWindowSubclass(hwnd, Some(edit_proc), id);
            }
            _ => {}
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }
}
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let create = &*(lp as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<State>;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        if msg == WM_ERASEBKGND {
            return 1;
        }
        if msg == WM_PAINT {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let painted = if let Ok(mut state) = (*ptr).try_borrow_mut() {
                state.paint(dc, false);
                true
            } else {
                false
            };
            EndPaint(hwnd, &ps);
            // A synchronous Win32 geometry change may reenter the window
            // procedure while the model is borrowed. Never lose that paint.
            if !painted {
                InvalidateRect(hwnd, null(), 0);
            }
            return 0;
        }
        let Ok(mut state) = (*ptr).try_borrow_mut() else {
            return DefWindowProcW(hwnd, msg, wp, lp);
        };
        match msg {
            WM_PRINTCLIENT | WM_PRINT => {
                state.paint(wp as HDC, true);
                0
            }
            WM_SIZE | WM_DPICHANGED => {
                state.redraw();
                0
            }
            WM_TIMER if wp == TIMER => {
                state.timer();
                0
            }
            SEARCH_READY => {
                state.search_result();
                0
            }
            EDIT_KEY => isize::from(state.key(wp, lp as u16)),
            DISMISS_MENU => {
                state.close_menu();
                0
            }
            WM_COMMAND => {
                let id = wp & 0xffff;
                let notification = (wp >> 16) & 0xffff;
                if notification == EN_CHANGE as usize {
                    state.changed(id);
                } else if id == QUERY && notification == EN_MAXTEXT as usize {
                    state.notify(QUERY_TOO_LONG, true);
                    state.redraw();
                }
                0
            }
            WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
                let dc = wp as HDC;
                SetTextColor(
                    dc,
                    colorref(state.colors.get(if lp as HWND == state.edits.input {
                        "input"
                    } else {
                        "txt"
                    })),
                );
                SetBkColor(dc, colorref(state.colors.get("bg")));
                state.edits.brush as LRESULT
            }
            WM_MOUSEMOVE => {
                let (x, y) = mouse(lp);
                let mut track = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                TrackMouseEvent(&mut track);
                state.mouse_move(x, y);
                SetCursor(LoadCursorW(null_mut(), state.cursor_at(x, y)));
                0
            }
            WM_MOUSELEAVE => {
                state.hover = None;
                state.tip_shown = false;
                state.redraw();
                0
            }
            WM_LBUTTONDOWN => {
                let (x, y) = mouse(lp);
                state.mouse_down(x, y);
                0
            }
            WM_LBUTTONUP => {
                let (x, y) = mouse(lp);
                state.mouse_up(x, y);
                0
            }
            WM_LBUTTONDBLCLK => {
                let (x, y) = mouse(lp);
                state.double_click(x, y);
                0
            }
            WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
                let (x, y) = mouse(lp);
                state.dismiss_outside(x, y);
                0
            }
            WM_RBUTTONUP => {
                let (x, y) = mouse(lp);
                state.right_click(x, y);
                0
            }
            WM_CAPTURECHANGED => {
                state.drag = None;
                state.scroll_drag = None;
                state.h_drag = None;
                0
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let (x, y) = mouse(lp);
                let mut p = POINT {
                    x: x as i32,
                    y: y as i32,
                };
                ScreenToClient(hwnd, &mut p);
                state.wheel(
                    (wp >> 16) as i16,
                    p.x as f32,
                    p.y as f32,
                    msg == WM_MOUSEHWHEEL,
                );
                0
            }
            WM_NCHITTEST => {
                let mut point = POINT {
                    x: (lp as u16 as i16) as i32,
                    y: ((lp >> 16) as u16 as i16) as i32,
                };
                if ScreenToClient(hwnd, &mut point) == 0 {
                    return HTTRANSPARENT as LRESULT;
                }
                let mut client = RECT::default();
                GetClientRect(hwnd, &mut client);
                let right = if state.clip.width > 0 {
                    state.clip.width.min(client.right)
                } else {
                    client.right
                };
                let top = state.clip.inset.max(0);
                let bottom = (client.bottom - state.clip.bottom).max(top);
                if point.x >= 0 && point.x < right && point.y >= top && point.y < bottom {
                    HTCLIENT as LRESULT
                } else {
                    HTTRANSPARENT as LRESULT
                }
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                if state.key(0, wp as u16) {
                    0
                } else {
                    DefWindowProcW(hwnd, msg, wp, lp)
                }
            }
            WM_CHAR => {
                if wp >= 32 && wp != 127 && state.active().is_some_and(Tab::can_type) {
                    state.input_focus();
                    SendMessageW(state.edits.input, WM_CHAR, wp, lp);
                    let draft = state.edits.text(INPUT);
                    if let Some(t) = state.active_mut() {
                        t.draft = draft;
                    }
                    state.redraw();
                }
                0
            }
            WM_SYSCHAR if state.search_open && search_syschar(wp) => 0,
            WM_IME_STARTCOMPOSITION => {
                if state.active().is_some_and(Tab::can_type) {
                    state.input_focus();
                }
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_SETFOCUS | WM_KILLFOCUS => {
                if msg == WM_KILLFOCUS && state.menu.is_some()
                    && mouse_buttons() != 0 && outside_run(hwnd)
                {
                    PostMessageW(hwnd, DISMISS_MENU, 0, 0);
                }
                state.caret_visible = true;
                state.blink = Instant::now();
                state.redraw();
                0
            }
            WM_SETCURSOR => {
                if wp as HWND != hwnd || lp as u16 as u32 != HTCLIENT {
                    return DefWindowProcW(hwnd, msg, wp, lp);
                }
                let mut p = POINT::default();
                if GetCursorPos(&mut p) == 0 || ScreenToClient(hwnd, &mut p) == 0 {
                    return DefWindowProcW(hwnd, msg, wp, lp);
                }
                SetCursor(LoadCursorW(
                    null_mut(),
                    state.cursor_at(p.x as f32, p.y as f32),
                ));
                1
            }
            WM_NCDESTROY => {
                KillTimer(hwnd, TIMER);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

pub struct NativeView {
    hwnd: HWND,
    state: Box<RefCell<State>>,
}
impl NativeView {
    pub fn new(
        parent: HWND,
        proxy: EventLoopProxy<String>,
        css: Option<&str>,
    ) -> Result<Self, String> {
        let renderer = Renderer::new().map_err(|e| e.to_string())?;
        let sender = proxy.clone();
        let mut state = Box::new(RefCell::new(State::new(
            move |message| {
                let _ = sender.send_event(message.to_string());
            },
            Some(renderer),
            css.map_or_else(Colors::default, Colors::from_css),
        )));
        let hwnd = unsafe {
            let instance = GetModuleHandleW(null());
            let class = WNDCLASSW {
                style: CS_DBLCLKS,
                lpfnWndProc: Some(wndproc),
                hInstance: instance,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                lpszClassName: w!("WincPythonRunNativeView"),
                ..Default::default()
            };
            RegisterClassW(&class);
            CreateWindowExW(
                WS_EX_NOPARENTNOTIFY,
                w!("WincPythonRunNativeView"),
                w!("运行输出"),
                WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
                0,
                0,
                1,
                1,
                parent,
                null_mut(),
                instance,
                (&mut *state as *mut RefCell<State>).cast(),
            )
        };
        if hwnd.is_null() {
            return Err("创建原生 Run 窗口失败".into());
        }
        let view = Self { hwnd, state };
        {
            let mut s = view.state.borrow_mut();
            s.hwnd = hwnd;
            unsafe {
                for id in [QUERY, INPUT, LOOKUP] {
                    let edit = CreateWindowExW(
                        WS_EX_NOPARENTNOTIFY,
                        w!("EDIT"),
                        w!(""),
                        WS_CHILD | WS_TABSTOP | ES_AUTOHSCROLL as u32,
                        0,
                        0,
                        1,
                        1,
                        hwnd,
                        id as HMENU,
                        GetModuleHandleW(null()),
                        null(),
                    );
                    if edit.is_null() {
                        return Err("创建原生输入框失败".into());
                    }
                    SetWindowSubclass(edit, Some(edit_proc), id, 0);
                    SendMessageW(edit, EM_SETLIMITTEXT, EDIT_LIMIT, 0);
                    match id {
                        QUERY => {
                            s.edits.query = edit;
                            SendMessageW(edit, EM_SETCUEBANNER, 1, w!("查找") as LPARAM);
                        }
                        INPUT => s.edits.input = edit,
                        _ => {
                            s.edits.lookup = edit;
                            SendMessageW(
                                edit,
                                EM_SETCUEBANNER,
                                1,
                                w!("查找 Python 解释器") as LPARAM,
                            );
                        }
                    }
                }
                let bg = s.colors.get("bg");
                s.edits.update_brush(bg);
                SetTimer(hwnd, TIMER, 80, None);
            }
        }
        let _ = proxy.send_event(json!({"op":"ready"}).to_string());
        Ok(view)
    }
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }
    pub fn receive(&self, msg: Value) {
        let theme = msg[0] == "theme";
        self.state.borrow_mut().receive(&msg);
        unsafe {
            InvalidateRect(self.hwnd, null(), 0);
            if theme && IsWindowVisible(self.hwnd) != 0 {
                UpdateWindow(self.hwnd);
            }
        }
    }
    pub fn set_bounds(&self, [x, y, w, h]: [i32; 4]) -> Result<(), ()> {
        unsafe {
            if SetWindowPos(
                self.hwnd,
                null_mut(),
                x,
                y,
                w.max(1),
                h.max(1),
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOCOPYBITS,
            ) != 0
            {
                InvalidateRect(self.hwnd, null(), 0);
                Ok(())
            } else {
                Err(())
            }
        }
    }
    pub fn reparent(&self, parent: isize) -> Result<(), ()> {
        unsafe {
            SetParent(self.hwnd, parent as HWND);
            if GetParent(self.hwnd) == parent as HWND {
                Ok(())
            } else {
                Err(())
            }
        }
    }
    pub fn set_visible(&self, visible: bool) -> Result<(), ()> {
        if !visible {
            self.dismiss_menu();
        }
        unsafe {
            ShowWindow(self.hwnd, if visible { SW_SHOWNA } else { SW_HIDE });
            if visible {
                InvalidateRect(self.hwnd, null(), 0);
            }
        }
        Ok(())
    }
    pub fn dismiss_menu(&self) {
        let mut state = self.state.borrow_mut();
        if state.menu.is_some() {
            state.close_menu();
        }
    }
    pub fn invalidate_frame(&self) {
        unsafe {
            InvalidateRect(self.hwnd, null(), 0);
        }
    }
    pub fn present_frame(&self) {
        self.invalidate_frame();
        unsafe {
            UpdateWindow(self.hwnd);
        }
    }
    // Prepare the next card before making any new rows visible. Otherwise
    // the compositor can briefly show old title pixels in those rows while
    // Direct2D is still rendering the new frame.
    pub fn prepare_resize(
        &self,
        [w, h]: [i32; 2],
        previous: Option<i32>,
        divider: bool,
    ) -> Option<Replay> {
        let mut state = self.state.borrow_mut();
        let size = [w as u32, h as u32];
        let mode = previous
            .filter(|_| state.renderer.as_ref().and_then(|r| r.cached(size)).is_some())
            .map_or(Replay::Bitmap, |y| state.resize_replay(w, h, y, divider));
        let rows = match mode {
            Replay::Divider { .. } => return Some(mode),
            Replay::Top { bottom } => bottom as u32,
            Replay::Bitmap => size[1],
        };
        let mut renderer = state.renderer.take()?;
        let ready = renderer.prepare_rows(size[0], size[1], rows, |c| state.render(c, w, h)).is_ok();
        state.renderer = Some(renderer);
        ready.then_some(mode)
    }
    pub fn present_motion_frame(&self, mode: Replay) {
        self.state.borrow_mut().replay_frame = Some(mode);
        let band = match mode {
            Replay::Divider { top, bottom } => Some((top, bottom)),
            Replay::Top { bottom } => Some((0, bottom)),
            Replay::Bitmap => None,
        };
        if let Some((top, bottom)) = band {
            let mut dirty = RECT::default();
            unsafe {
                GetClientRect(self.hwnd, &mut dirty);
                dirty.top = top;
                dirty.bottom = bottom;
                InvalidateRect(self.hwnd, &dirty, 0);
                UpdateWindow(self.hwnd);
            }
        } else {
            self.present_frame();
        }
        self.state.borrow_mut().replay_frame = None;
    }
    pub fn focus(&self) -> Result<(), ()> {
        let state = self.state.borrow();
        if state.python_picker_open() {
            state.edits.focus(LOOKUP, false);
        } else {
            state.focus();
        }
        Ok(())
    }
    pub fn clip(
        &self,
        inset: i32,
        width: i32,
        right: i32,
        header: i32,
        bottom: i32,
    ) {
        let clip = Clip {
            inset,
            width,
            right,
            header,
            bottom,
        };
        self.state.borrow_mut().set_clip(clip);
    }
}
impl Drop for NativeView {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(self.hwnd) != 0 {
                DestroyWindow(self.hwnd);
            }
        }
    }
}

pub fn print_log(owner: HWND, text: &str) -> Result<(), String> {
    use windows_sys::Win32::{Storage::Xps::*, UI::Controls::Dialogs::*};
    unsafe {
        let mut dialog = PRINTDLGW {
            lStructSize: std::mem::size_of::<PRINTDLGW>() as u32,
            hwndOwner: owner,
            Flags: PD_RETURNDC | PD_NOPAGENUMS | PD_NOSELECTION | PD_USEDEVMODECOPIESANDCOLLATE,
            nCopies: 1,
            ..Default::default()
        };
        let ok = PrintDlgW(&mut dialog) != 0;
        if !dialog.hDevMode.is_null() {
            GlobalFree(dialog.hDevMode);
        }
        if !dialog.hDevNames.is_null() {
            GlobalFree(dialog.hDevNames);
        }
        if !ok {
            return if CommDlgExtendedError() == 0 {
                Ok(())
            } else {
                Err("无法打开打印对话框".into())
            };
        }
        let dc = dialog.hDC;
        if dc.is_null() {
            return Err("打印机不可用".into());
        }
        let dpi = GetDeviceCaps(dc, LOGPIXELSY as i32).max(96);
        let font = CreateFontW(
            -(dpi * 10 / 72),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            DEFAULT_QUALITY as u32,
            FIXED_PITCH as u32,
            wide(paint::mono_family()).as_ptr(),
        );
        let old = SelectObject(dc, font);
        SetTextColor(dc, 0);
        SetBkMode(dc, TRANSPARENT as i32);
        let mut metrics = TEXTMETRICW::default();
        GetTextMetricsW(dc, &mut metrics);
        let h = (metrics.tmHeight + metrics.tmExternalLeading).max(12);
        let margin = dpi / 2;
        let width = (GetDeviceCaps(dc, HORZRES as i32) - 2 * margin).max(1);
        let height = (GetDeviceCaps(dc, VERTRES as i32) - 2 * margin).max(h);
        let cols = (width / metrics.tmAveCharWidth.max(1)).max(1) as usize;
        let info = DOCINFOW {
            cbSize: std::mem::size_of::<DOCINFOW>() as i32,
            lpszDocName: w!("Python Run"),
            ..Default::default()
        };
        let mut result = StartDocW(dc, &info) > 0;
        let mut page = false;
        let mut y = 0;
        if result {
            for line in text.lines() {
                let line = line.replace('\t', "    ");
                for (a, b) in console::segments(&line, cols) {
                    if !page || y + h > height {
                        if page && EndPage(dc) <= 0 {
                            result = false;
                            break;
                        }
                        if StartPage(dc) <= 0 {
                            result = false;
                            break;
                        }
                        page = true;
                        y = 0;
                    }
                    let utf16: Vec<u16> = line[a..b].encode_utf16().collect();
                    if TextOutW(dc, margin, margin + y, utf16.as_ptr(), utf16.len() as i32) == 0
                        && !utf16.is_empty()
                    {
                        result = false;
                        break;
                    }
                    y += h;
                }
                if !result {
                    break;
                }
            }
            if result && page {
                result = EndPage(dc) > 0;
            }
            if result {
                result = EndDoc(dc) > 0;
            } else {
                AbortDoc(dc);
            }
        }
        SelectObject(dc, old);
        DeleteObject(font);
        DeleteDC(dc);
        if result {
            Ok(())
        } else {
            Err("打印日志失败".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tab() -> Tab {
        Tab::new(
            Request {
                action: "run".into(),
                file: PathBuf::from("C:/tmp/a.py"),
                root: PathBuf::from("C:/tmp"),
            },
            Vec::new(),
            None,
            1,
        )
    }
    fn lifecycle_state() -> (State, mpsc::Receiver<Value>) {
        let (tx, rx) = mpsc::channel();
        let mut state = State::new(move |v| tx.send(v).unwrap(), None, Colors::default());
        let mut t = tab();
        let path = PathBuf::from("C:/tmp/python.exe");
        t.choices.push(Python {
            name: "Python".into(),
            version: None,
            path: path.clone(),
        });
        t.py = Some(path);
        t.state = TaskState::Busy;
        state.tabs.push(t);
        state.active = Some(0);
        state.seq = 1;
        (state, rx)
    }
    #[test]
    fn console_size_tracks_winc_zoom_and_resets_to_its_default() {
        let (mut state, rx) = lifecycle_state();
        assert_eq!(state.prefs.size, 12);
        state.set_font(2);
        assert_eq!(rx.try_recv().unwrap()["size"], 14);
        state.set_font(0);
        assert_eq!(rx.try_recv().unwrap()["size"], 12);
        let mut renderer = Renderer::new().unwrap();
        let frame = crate::badge::Surface::new(960, 400).unwrap();
        for (zoom, row) in [(0.9, 17.), (1., 18.), (1.25, 23.), (1.5, 28.)] {
            state.colors.zoom = zoom;
            renderer.draw(frame.dc(), 960, 400, |c| state.render(c, 960, 400)).unwrap();
            assert_eq!(state.line_height, row);
            let caret = console_caret(5., 10., row, zoom);
            assert_eq!(caret.y - 10., 10. + row - caret.bottom());
            assert_eq!(state.edits.font_key.1, (12. * zoom).round() as u32);
        }
    }
    #[test]
    fn floating_resize_cursors_match_all_eight_drag_directions() {
        let (mut state, rx) = lifecycle_state();
        state.frame = Rect::new(0., 0., 700., 350.);
        state.scale = 1.;
        assert!(state.resize_edge(2., 2.).is_none());
        state.prefs.dock = false;
        for (x, y, dir, cursor) in [
            (3., 3., "nw", IDC_SIZENWSE),
            (697., 3., "ne", IDC_SIZENESW),
            (3., 347., "sw", IDC_SIZENESW),
            (697., 347., "se", IDC_SIZENWSE),
            (350., 3., "n", IDC_SIZENS),
            (350., 347., "s", IDC_SIZENS),
            (3., 175., "w", IDC_SIZEWE),
            (697., 175., "e", IDC_SIZEWE),
        ] {
            assert_eq!(state.cursor_at(x, y), cursor);
            state.mouse_down(x, y);
            assert_eq!(rx.try_recv().unwrap(), json!({"op":"resize","text":dir}));
        }
        state.prefs.expand = true;
        assert!(state.resize_edge(697., 347.).is_none());
    }
    #[test]
    fn divider_replay_matches_redrawing_the_card_and_skips_live_prompts() {
        use crate::badge::Surface;
        let (mut state, _rx) = lifecycle_state();
        let mut renderer = Renderer::new().unwrap();
        let (w, h) = (900, 720);
        let mut target = Surface::new(w, h).unwrap();
        let mut reference = Surface::new(w, h).unwrap();
        let draw = |renderer: &mut Renderer, state: &mut State, dest: &Surface| {
            renderer.draw(dest.dc(), w as u32, h as u32, |c| state.render(c, w, h)).unwrap();
        };
        draw(&mut renderer, &mut state, &reference);
        let src = renderer.cached([w as u32, h as u32]).unwrap().dc();
        assert!(!state.replay_divider(target.dc(), src, w, h));
        state.tabs[0].state = TaskState::Done;
        state.tabs[0].editing = false;
        state.tabs[0].write("one\ntwo\n", Ink::Output, true, 100);
        for active in [Some(0), None] {
            state.active = active;
            for (from, to) in [(300, 90), (90, 300)] {
                state.clip.inset = from;
                draw(&mut renderer, &mut state, &reference);
                let src = renderer.cached([w as u32, h as u32]).unwrap().dc();
                state.clip.inset = to;
                assert!(state.replay_divider(target.dc(), src, w, h));
                draw(&mut renderer, &mut state, &reference);
                unsafe { GdiFlush() };
                // Include the retired header above the visible top.
                let mismatch = target.pixels().iter()
                    .zip(reference.pixels().iter())
                    .position(|(a, b)| (a ^ b) & 0xffffff != 0);
                assert_eq!(mismatch, None, "from {from} to {to}, active {active:?}");
                state.clip.inset = h - 120;
                assert!(!state.replay_divider(target.dc(), src, w, h));
            }
        }
    }
    #[test]
    fn repeated_divider_updates_match_full_repaints_including_vacated_rows() {
        use crate::badge::Surface;
        use windows_sys::Win32::Graphics::Gdi::{IntersectClipRect, RestoreDC, SaveDC};
        let (mut state, _rx) = lifecycle_state();
        state.tabs.clear();
        state.active = None;
        let mut cache = Renderer::new().unwrap();
        let mut renderer = Renderer::new().unwrap();
        let (w, h) = (900, 720);
        let mut target = Surface::new(w, h).unwrap();
        let mut reference = Surface::new(w, h).unwrap();
        let mut previous = 300;
        state.clip.inset = previous;
        cache.draw(target.dc(), w as u32, h as u32, |c| state.render(c, w, h)).unwrap();
        let src = cache.cached([w as u32, h as u32]).unwrap().dc();
        for next in [280, 200, 10, 38, 320, 319] {
            state.clip.inset = next;
            let (content, _) = state.divider_bands(w, h).unwrap();
            let Replay::Divider { top, bottom } = Replay::divider(previous, next, content) else {
                unreachable!()
            };
            let dc = target.dc();
            unsafe {
                let saved = SaveDC(dc);
                assert_ne!(IntersectClipRect(dc, 0, top, w, bottom), 0);
                assert!(state.replay_divider(dc, src, w, h));
                assert_ne!(RestoreDC(dc, saved), 0);
            }
            let (mut expected, _rx) = lifecycle_state();
            expected.tabs.clear();
            expected.active = None;
            expected.clip.inset = next;
            renderer.draw(reference.dc(), w as u32, h as u32, |c| expected.render(c, w, h)).unwrap();
            unsafe { GdiFlush() };
            let mismatch = target.pixels().iter().zip(reference.pixels().iter())
                .position(|(a, b)| (a ^ b) & 0xffffff != 0);
            assert_eq!(mismatch, None, "from {previous} to {next}");
            previous = next;
        }
    }
    #[test]
    fn changing_title_geometry_only_repaints_the_moving_part_of_a_quiet_console() {
        use crate::{badge::Surface, dock::Area};
        let (mut state, _rx) = lifecycle_state();
        let (mut expected, _rx2) = lifecycle_state();
        let (w, h) = (1100, 900);
        for s in [&mut state, &mut expected] {
            s.tabs[0].state = TaskState::Done;
            s.tabs[0].editing = false;
            s.tabs[0].write("one\ntwo\n", Ink::Output, true, 100);
            s.clip.inset = 300;
        }
        let mut cache = Renderer::new().unwrap();
        let mut renderer = Renderer::new().unwrap();
        let mut target = Surface::new(w, h).unwrap();
        let mut reference = Surface::new(w, h).unwrap();
        let draw_size = [w as u32, h as u32];
        cache.prepare(draw_size[0], draw_size[1], |c| state.render(c, w, h)).unwrap();
        let mut previous = 126;
        for (next, progress) in [(104, 25), (70, 421), (25, 830), (0, 1000), (55, 615), (166, 0)] {
            let [right, header] = Area::Resizing(progress).controls(1.);
            state.clip = Clip { inset: next, right, header, ..Clip::default() };
            expected.clip = state.clip;
            let Replay::Top { bottom } = state.resize_replay(w, h, previous, false) else {
                panic!("expected a partial frame")
            };
            assert!(bottom < h);
            let frame = cache.prepare_rows(draw_size[0], draw_size[1], bottom as u32,
                |c| state.render(c, w, h)).unwrap();
            assert!(frame.present(target.dc()));
            renderer.draw(reference.dc(), draw_size[0], draw_size[1],
                |c| expected.render(c, w, h)).unwrap();
            unsafe { GdiFlush() };
            let mismatch = target.pixels().iter().zip(reference.pixels().iter())
                .position(|(a, b)| (a ^ b) & 0xffffff != 0);
            assert_eq!(mismatch, None, "from {previous} to {next}, rows {bottom}");
            previous = next;
        }
    }
    #[test]
    fn file_tab_keeps_the_extension_and_combined_glyphs() {
        let mut t = tab();
        t.req.file = PathBuf::from("C:/tmp/package.py");
        assert_eq!(title(&t.req), "package.py");
        let label = compact_tab("调试👨‍💻文件a.pyw", |s| {
            (s.graphemes(true).count() <= 8).then(|| s.to_owned())
        });
        assert_eq!(label.as_deref(), Some("调试…a.pyw"));
        let label = compact_tab("e\u{301}abcdef.py", |s| {
            (s.graphemes(true).count() <= 5).then(|| s.to_owned())
        });
        assert_eq!(label.as_deref(), Some("e\u{301}….py"));
    }
    #[test]
    fn file_tabs_keep_the_active_tab_and_close_button_inside_the_header() {
        let (mut state, _rx) = lifecycle_state();
        for id in 2..=9 {
            let mut t = tab();
            t.id = id;
            t.req.file = PathBuf::from(format!("C:/tmp/重复的长文件名_测试_{id}.pyw"));
            t.pinned = true;
            state.tabs.push(t);
        }
        state.active = Some(8);
        let mut renderer = Renderer::new().unwrap();
        let frame = crate::badge::Surface::new(1200, 300).unwrap();
        for (width, scale) in [(1100, 1.), (720, 1.25), (400, 1.5)] {
            state.colors.zoom = scale;
            renderer.draw(frame.dc(), width as u32, 300, |c| state.render(c, width, 300)).unwrap();
            let rect = |a| state.hits.iter().find(|hit| hit.action == a).unwrap().rect;
            let active = rect(Action::Tab(9));
            let close = rect(Action::Close(9));
            assert_eq!(active.h, 26. * scale);
            assert!((80. * scale..=180. * scale).contains(&active.w));
            assert!(active.right() < state.anchor("python").x);
            assert_eq!(close.right(), active.right() - 6. * scale);
            assert_eq!(state.hit_at(close.x + 1., close.y + 1.).unwrap().action, Action::Close(9));
        }
    }
    #[test]
    fn header_actions_stay_aligned_and_clickable_across_layouts() {
        use crate::dock::Area;
        let mut renderer = Renderer::new().unwrap();
        let frame = crate::badge::Surface::new(1280, 300).unwrap();
        let (mut state, rx) = lifecycle_state();
        for scale in [0.9, 1., 1.25, 1.5] {
            state.colors.zoom = scale as f32;
            let mut normal = None;
            for area in [Area::Shared, Area::Terminal, Area::Maximized, Area::Terminal] {
                let [right, header] = area.controls(scale);
                state.set_clip(Clip {
                    right,
                    header,
                    ..Clip::default()
                });
                renderer
                    .draw(frame.dc(), 1280, 300, |c| state.render(c, 1280, 300))
                    .unwrap();
                let actions = ["python", "max", "dock", "hide"];
                let rects = actions.map(|op| state.anchor(op));
                if area != Area::Maximized {
                    assert_eq!(*normal.get_or_insert(rects), rects);
                }
                for (op, rect) in actions.into_iter().zip(rects) {
                    let x = rect.x + rect.w / 2.;
                    let y = rect.y + rect.h / 2.;
                    assert_eq!(y, state.header.h / 2.);
                    assert!(rect.right() <= state.frame.right() - right as f32);
                    assert_eq!(state.hit_at(x, y).unwrap().action, Action::Command(op));
                    if op != "python" {
                        state.mouse_down(x, y);
                        assert_eq!(rx.try_recv().unwrap()["op"], op);
                    }
                }
            }
        }
    }
    #[test]
    fn tooltip_keeps_chinese_shortcuts_and_long_paths_inside_the_panel() {
        use windows::Win32::Graphics::DirectWrite::{DWRITE_LINE_METRICS, DWRITE_TEXT_METRICS};
        let renderer = Renderer::new().unwrap();
        let path = format!("选择 Python 解释器 D:/项目/{}/python.exe", "environment".repeat(10));
        for s in [0.75, 1., 1.25, 1.5, 2.] {
            let frame = Rect::new(0., 125., 320. * s, 240. * s);
            let anchor = Rect::new(frame.right() - 30. * s, frame.y + 6. * s, 24. * s, 24. * s);
            for text in ["改为浮动窗口", "上一个错误  Shift+F8", "导出当前显示的日志", &path] {
                let (rect, layout) = tooltip_layout(
                    text, frame, anchor, anchor.right(), s, &[],
                    |label, w, h| renderer.layout(label, 12. * s, false, w, h),
                ).unwrap();
                let mut metrics = DWRITE_TEXT_METRICS::default();
                unsafe { layout.GetMetrics(&mut metrics).unwrap() };
                let mut lines = vec![DWRITE_LINE_METRICS::default(); metrics.lineCount as usize];
                let mut count = 0;
                unsafe { layout.GetLineMetrics(Some(&mut lines), &mut count).unwrap() };
                assert_eq!(lines.iter().map(|line| line.length as usize).sum::<usize>(),
                    text.encode_utf16().count(), "{text} at {s}");
                assert_eq!(count > 1, text == path);
                assert!(metrics.width + 16. * s <= rect.w && metrics.height + 8. * s <= rect.h);
                assert!(rect.x >= frame.x && rect.right() <= frame.right());
                assert!(rect.y >= anchor.bottom() && rect.bottom() <= frame.bottom());
            }
        }
    }
    #[test]
    fn tooltips_move_away_from_native_search_and_input_controls() {
        let renderer = Renderer::new().unwrap();
        for s in [0.9, 1., 1.25, 1.5, 2.] {
            let frame = Rect::new(0., 100., 580. * s, 145. * s);
            let r = |x, y, w, h| Rect::new(x * s, frame.y + y * s, w * s, h * s);
            let edits = [edit_bounds(r(70., 79., 184., 20.)), edit_bounds(r(48., 108., 500., 21.))];
            for (anchor, tip) in [
                (r(6., 41., 24., 24.), "重新运行  Shift+F10"),
                (r(60., 41., 24., 24.), "更多操作"),
                (r(8., 77., 22., 22.), "上一个错误  Shift+F8"),
                (r(260., 79., 19., 20.), "区分大小写"),
                (r(370., 76., 24., 25.), "仅显示匹配行"),
                (r(550., 76., 24., 25.), "关闭查找  Esc"),
            ] {
                let (rect, layout) = tooltip_layout(
                    tip, frame, anchor, anchor.x + 10. * s, s, &edits,
                    |label, w, h| renderer.layout(label, 12. * s, false, w, h),
                ).unwrap();
                assert!(!edits.iter().any(|edit| intersect(rect, *edit)), "{tip} at {s}");
                assert!(!intersect(rect, anchor));
                assert_eq!(paint::text_width(&layout), paint::text_width(
                    &renderer.layout(tip, 12. * s, false, 800., 40.).unwrap()));
            }
        }
    }
    #[test]
    fn notification_uses_measured_width_and_preserves_path_ends() {
        let renderer = Renderer::new().unwrap();
        for s in [0.9, 1., 1.25, 1.5] {
            let width = 180. * s;
            let layout = |text: &str| renderer.layout(text, 12. * s, false, width, 30. * s);
            let short = "下一次运行使用 Python 3.12";
            let full = notification_layout(short, width, layout).unwrap();
            assert_eq!(paint::text_width(&full), paint::text_width(&layout(short).unwrap()));
            let text = format!("错误 C:/{}python.exe", "数据/e\u{301}/".repeat(20));
            let small = notification_layout(&text, width, layout).unwrap();
            assert!(paint::text_width(&small) <= width);
            assert!(paint::text_width(&small) > 0.8 * width);
        }
    }
    #[test]
    fn interpreter_notification_uses_picker_label_and_keeps_full_path() {
        let (mut state, _rx) = lifecycle_state();
        let tab = &state.tabs[0];
        let path = PathBuf::from("C:/Users/example/Programs/Python/Python312/python.exe");
        let choices = [Python {
            name: "Python312".into(),
            version: Some("3.12.4".into()),
            path: path.clone(),
        }];
        state.receive(&json!(["choices", tab.req.root, choices, path, false, tab.id, false]));
        assert_eq!(state.toast.unwrap().0, "下一次运行使用 Python 3.12");
        assert_eq!(state.tabs[0].choices[0].path, path);
    }
    #[test]
    fn project_picker_never_turns_a_diff_into_a_script() {
        let (mut state, rx) = lifecycle_state();
        let t = state.tabs.pop().unwrap();
        state.active = None;
        let idle = Request {
            action: "show".into(),
            file: PathBuf::new(),
            root: t.req.root.clone(),
        };
        state.receive(&json!(["request", idle, t.choices, t.py]));
        assert!(state.tabs.is_empty());
        state.begin();
        assert!(rx.try_recv().is_err());
        state.command("python");
        state.action(Action::Pick(t.py.clone().unwrap()));
        let choice = rx.try_recv().unwrap();
        assert_eq!(choice["op"], "choose");
        assert_eq!(choice["runAfterPick"], false);
        state.receive(&json!([
            "choices", idle.root, t.choices, t.py, false, 0, false
        ]));
        assert!(state.active().is_none() && rx.try_recv().is_err());
        let mut req = t.req;
        req.action = "run".into();
        state.receive(&json!(["request", req, t.choices, t.py]));
        assert!(state.idle_project.is_none());
        assert_eq!(rx.try_recv().unwrap()["op"], "run");
    }
    #[test]
    fn stopping_or_killing_a_pending_rerun_cancels_the_restart() {
        for op in ["stop", "kill"] {
            let (mut state, rx) = lifecycle_state();
            state.command("rerun");
            assert_eq!(rx.try_recv().unwrap(), json!({"op":"stop","id":1}));
            state.command(op);
            assert_eq!(rx.try_recv().unwrap(), json!({"op":"kill","id":1}));
            state.receive(&json!(["exit", 1, 1]));
            assert_eq!(state.tabs[0].state, TaskState::Done);
            assert!(rx.try_recv().is_err());
        }
    }
    #[test]
    fn delayed_restart_preserves_other_tab_search_and_menu() {
        let (mut state, rx) = lifecycle_state();
        state.begin();
        assert_eq!(rx.try_recv().unwrap()["op"], "stop");
        let mut other = tab();
        other.id = 2;
        other.req.file = "C:/tmp/b.py".into();
        state.tabs.push(other);
        state.seq = 2;
        state.select(1);
        state.search_open = true;
        state.query = "still searching".into();
        state.command("more");
        let epoch = state.search_epoch;
        state.receive(&json!(["exit", 1, 0]));
        let run = rx.try_recv().unwrap();
        assert_eq!(run["op"], "run");
        assert_eq!(run["req"]["file"], "C:/tmp/a.py");
        assert_eq!(state.tabs[0].id, 3);
        assert_eq!(state.active().unwrap().id, 2);
        assert_eq!(state.search_epoch, epoch);
        assert!(state.menu.is_some_and(|m| m.kind == MenuKind::More));
    }
    #[test]
    fn popups_survive_pointer_travel_and_close_on_an_outside_click() {
        let (mut state, rx) = lifecycle_state();
        for kind in [MenuKind::More, MenuKind::Console, MenuKind::Python, MenuKind::Limit] {
            state.open_menu(kind, Rect::default());
            state.menu_rect = Rect::new(30., 35., 120., 140.);
            state.mouse_move(50., 55.);
            state.mouse_move(-250., -200.);
            assert!(state.menu.is_some());
            state.mouse_down(50., 55.);
            assert!(state.menu.is_some());
            state.mouse_down(260., 140.);
            assert!(state.menu.is_none());
            assert!(rx.try_recv().is_err());
        }
    }
    #[test]
    fn toolbar_rules_meet_and_visible_icons_have_equal_left_margins() {
        let (mut state, _rx) = lifecycle_state();
        state.prefs.wrap = false;
        state.tabs[0].follow = false;
        state.tabs[0].editing = false;
        state.tabs[0].state = TaskState::Done;
        let (w, h) = (960, 600);
        let mut target = crate::badge::Surface::new(w, h).unwrap();
        let mut renderer = Renderer::new().unwrap();
        for s in [0.9, 1., 1.25, 1.5, 2.] {
            state.colors.zoom = s;
            renderer.draw(target.dc(), w as u32, h as u32, |c| state.render(c, w, h)).unwrap();
            unsafe { GdiFlush() };
            let pixels = target.pixels();
            let pixel = |x: i32, y: i32| pixels[(y * w + x) as usize] & 0xffffff;
            let [r, g, b] = state.colors.get("line");
            let line = u32::from_be_bytes([0, r, g, b]);
            let top = state.header.bottom().round() as i32;
            let bottom = state.viewport.y.round() as i32;
            for y in [top - 1, bottom - 1] {
                assert!((0..w).all(|x| pixel(x, y) == line), "row {y}, zoom {s}");
            }
            let divider = (58. * s).round() as i32;
            let rail = (38. * s).round() as i32;
            assert!((top..bottom).all(|y| pixel(divider, y) == line));
            assert!((bottom..h).all(|y| pixel(rail, y) == line));
            let bg = state.colors.get("bg")[0];
            for op in ["rerun", "up", "down", "wrap", "follow", "print", "clear"] {
                let rect = state.anchor(op);
                let ink = (0..rail).find(|&x| {
                    (rect.y.ceil() as i32..rect.bottom().floor() as i32)
                        .any(|y| ((pixel(x, y) >> 16) as u8).abs_diff(bg) >= 12)
                }).unwrap();
                let tolerance = if s == 1. { 0 } else { 1 };
                assert!((ink - (13. * s).round() as i32).abs() <= tolerance,
                    "{op} left edge {ink}, zoom {s}");
            }
        }
    }
    #[test]
    fn toolbar_and_side_buttons_share_centers_and_spacing() {
        let (mut state, _rx) = lifecycle_state();
        let mut renderer = Renderer::new().unwrap();
        for scale in [0.9, 1., 1.25, 1.5, 2.] {
            state.colors.zoom = scale;
            renderer.prepare(1180, 640, |c| state.render(c, 1180, 640)).unwrap();
            let run = state.anchor("rerun");
            let same = |a: f32, b: f32| assert!((a - b).abs() < 0.01, "{a} != {b}");
            for (i, op) in ["stop", "more"].into_iter().enumerate() {
                let r = state.anchor(op);
                same(r.x - run.x, (i + 1) as f32 * 26. * scale);
                same(r.y, run.y);
                same(r.w, run.w);
            }
            for (i, op) in ["up", "down", "wrap", "follow", "print", "clear"].into_iter().enumerate() {
                let r = state.anchor(op);
                same(r.x, run.x);
                same(r.y - run.y, (i + 1) as f32 * 26. * scale);
                same(r.h, run.h);
            }
            same(state.viewport.y - run.bottom(), state.anchor("up").y - state.viewport.y);
        }
    }
    #[test]
    fn closing_popups_clears_transient_state_but_keeps_search_and_does_not_run() {
        let (mut state, rx) = lifecycle_state();
        state.search_open = true;
        state.query = "hello".into();
        for kind in [MenuKind::More, MenuKind::Console, MenuKind::Python, MenuKind::Limit,
            MenuKind::History, MenuKind::Confirm(1)] {
            state.open_menu(kind, Rect::default());
            state.menu_rect = Rect::new(1., 1., 120., 150.);
            state.hover = Some(Action::Command("clear"));
            state.tip_shown = true;
            state.keyboard_focus = Some(Action::Command("clear"));
            state.close_menu();
            assert!(state.menu.is_none() && state.hover.is_none() && !state.tip_shown);
            assert_eq!(state.menu_rect, Rect::default());
            assert!(state.keyboard_focus.is_none());
            assert!(state.search_open && state.query == "hello");
            assert!(rx.try_recv().is_err());
        }
    }
    #[test]
    fn first_run_picker_survives_initial_layout_and_bottom_animation() {
        let (mut state, rx) = lifecycle_state();
        state.tabs[0].state = TaskState::Idle;
        let path = state.tabs[0].py.take().unwrap();
        state.begin();
        state.lookup = "311".into();
        for bottom in [124, 63, 8, 0] {
            state.set_clip(Clip {
                width: 970,
                bottom,
                ..Clip::default()
            });
            assert!(state.python_picker_open());
            assert_eq!(state.lookup, "311");
            assert!(rx.try_recv().is_err());
        }
        state.action(Action::Pick(path));
        assert_eq!(rx.try_recv().unwrap()["runAfterPick"], true);
        assert!(!state.python_picker_open());
        state.set_clip(Clip::default());
        assert!(state.menu.is_none());
    }
    #[test]
    fn cancelled_python_picker_cannot_run_on_a_later_selection() {
        let (mut state, rx) = lifecycle_state();
        state.tabs[0].state = TaskState::Idle;
        let path = state.tabs[0].py.take().unwrap();
        state.begin();
        assert!(state.key(LOOKUP, VK_ESCAPE));
        state.set_clip(Clip {
            width: 960,
            ..Clip::default()
        });
        assert!(state.menu.is_none());
        state.command("python");
        state.action(Action::Pick(path.clone()));
        let choice = rx.try_recv().unwrap();
        assert_eq!(choice["op"], "choose");
        assert_eq!(choice["runAfterPick"], false);
        state.receive(&json!([
            "choices",
            "C:/tmp",
            state.tabs[0].choices,
            path,
            false,
            1,
            choice["runAfterPick"]
        ]));
        assert_eq!(state.tabs[0].state, TaskState::Idle);
        assert!(rx.try_recv().is_err());
    }
    #[test]
    fn rescanning_does_not_launch_until_explicit_selection_or_reopen_a_cancelled_picker() {
        let (mut state, rx) = lifecycle_state();
        state.tabs[0].state = TaskState::Idle;
        let path = state.tabs[0].py.take().unwrap();
        let mut response = json!([
            "choices",
            "C:/tmp",
            state.tabs[0].choices,
            path,
            true,
            1,
            true
        ]);
        state.begin();
        state.command("refresh");
        assert_eq!(rx.try_recv().unwrap()["op"], "refresh");
        state.receive(&response);
        assert!(rx.try_recv().is_err());
        state.action(Action::Pick(path));
        assert_eq!(rx.try_recv().unwrap()["runAfterPick"], true);
        response[4] = json!(false);
        state.receive(&response);
        assert_eq!(rx.try_recv().unwrap()["op"], "run");
        state.receive(&response);
        response[4] = json!(true);
        state.receive(&response);
        assert!(state.menu.is_none());
        assert!(rx.try_recv().is_err());
    }
    #[test]
    fn close_confirmation_works_even_after_natural_exit() {
        let (mut state, rx) = lifecycle_state();
        state.close_tab(1);
        state.receive(&json!(["exit", 1, 0]));
        state.action(Action::Confirm(1));
        assert!(state.tabs.is_empty());
        assert_eq!(rx.try_recv().unwrap()["op"], "close");
        assert!(rx.try_recv().is_err());
    }
    #[test]
    fn confirmed_close_wins_over_a_queued_rerun() {
        let (mut state, rx) = lifecycle_state();
        state.begin();
        assert_eq!(rx.try_recv().unwrap()["op"], "stop");
        state.close_tab(1);
        state.action(Action::Confirm(1));
        assert_eq!(rx.try_recv().unwrap()["op"], "kill");
        state.begin();
        state.receive(&json!(["exit", 1, 0]));
        assert!(state.tabs.is_empty());
        assert_eq!(rx.try_recv().unwrap()["op"], "close");
        assert!(rx.try_recv().is_err());
    }
    #[test]
    fn native_wrapping_index_updates_after_append_trim_and_clear() {
        let mut t = tab();
        let mut map = RowMap::default();
        t.write("12345678\nabc\n", Ink::Output, true, 10);
        map.update(&t, true, 4, false, 0, &[]);
        assert_eq!(map.count(), 3);
        assert_eq!(map.at(1), Some((0, 1)));
        assert_eq!(map.position(1), Some(2));
        t.write("defgh\n", Ink::Output, true, 2);
        map.update(&t, true, 4, false, 0, &[]);
        assert_eq!(map.count(), 3);
        assert_eq!(map.at(0), Some((1, 0)));
        assert_eq!(map.at(2), Some((2, 1)));
        t.buffer.clear();
        map.update(&t, true, 4, false, 0, &[]);
        assert_eq!(map.count(), 0);
    }
    #[test]
    fn paused_tab_keeps_visible_rows_while_process_output_rolls() {
        let mut t = tab();
        t.write("one\ntwo\n", Ink::Output, true, 2);
        t.paused = Some(t.buffer.clone());
        t.write("three\n", Ink::Error, true, 2);
        assert_eq!(t.output().rows.front().unwrap().text, "one");
        assert_eq!(t.paused.as_ref().unwrap().rows.front().unwrap().text, "two");
        let old = t.buffer.base;
        t.buffer = t.paused.take().unwrap();
        t.after_trim(old);
        assert_eq!(t.buffer.rows.back().unwrap().text, "three");
    }
    #[test]
    fn progress_replacement_rejects_stale_frame_and_repairs_positions() {
        let mut t = tab();
        t.write(&"x".repeat(85), Ink::Output, true, 10);
        let visible = Arc::downgrade(t.buffer.shared_row(0).unwrap());
        assert_eq!(
            frame_text(t.output(), 0, &visible, 0..85).unwrap().len(),
            85
        );
        let from = Position { row: 0, byte: 1 };
        let to = Position { row: 0, byte: 85 };
        t.selection = Some((from, to));
        t.caret = Some(to);
        t.write("\r中", Ink::Output, true, 10);
        assert!(frame_text(t.output(), 0, &visible, 0..85).is_none());
        assert_eq!(t.caret.unwrap().byte, 3);
        assert_eq!(t.selection.unwrap().0.byte, 0);
        let current = Arc::downgrade(t.buffer.shared_row(0).unwrap());
        assert!(frame_text(t.output(), 0, &current, 0..1).is_none());
        assert_eq!(frame_text(t.output(), 0, &current, 0..3), Some("中"));
        t.write("\rabc", Ink::Output, true, 10);
        assert!(frame_text(t.output(), 0, &current, 0..3).is_none());
        let current = Arc::downgrade(t.buffer.shared_row(0).unwrap());
        t.write("def", Ink::Output, true, 10);
        assert!(frame_text(t.output(), 0, &current, 0..3).is_none());
        t.write("\ntrim\n", Ink::Output, true, 1);
        assert!(t.caret.is_none() && t.selection.is_none());
        assert!(valid_position(t.output(), from).is_none());
    }
    #[test]
    fn long_match_reveals_its_wrapped_segment_or_horizontal_span() {
        let mut t = tab();
        let text = format!("{}NEEDLE", "X".repeat(3000));
        t.write(&text, Ink::Output, true, 10);
        let line = t.buffer.shared_row(0).unwrap();
        let mut cache = LineCache::default();
        let wrapped = cache.get(line, 100);
        assert_eq!(wrapped.segment_of(3000), 30);
        assert_eq!(wrapped.segment_of(2999), 29);
        assert_eq!(wrapped.segment_of(text.len()), 30);
        assert_eq!(wrapped.segment(30, text.len()), (3000, 3006));
        let plain = cache.get(line, 0);
        let left = reveal_horizontal(0., 920., 25200., 25250.4);
        assert!(left > 0. && left <= 25200. && left + 920. >= 25250.4);
        let (start, end, _) = plain.visible_part(0, text.len(), left, 920., 8.4);
        assert!(start <= 3000 && end >= 3006 && end - start < 140);
        assert_eq!(reveal_horizontal(left, 920., 8., 11.), 0.);
        assert_eq!(reveal_horizontal(10., 100., 120., 900.), 120.);
    }
    #[test]
    fn cache_keeps_only_the_current_wrapping_and_line_generation() {
        let mut t = tab();
        t.write(&"a".repeat(500_000), Ink::Output, true, 10);
        let mut cache = LineCache::default();
        let line = t.buffer.shared_row(0).unwrap();
        let first = cache.get(line, 100).pieces.as_ptr();
        for _ in 0..10 {
            assert_eq!(cache.get(line, 100).pieces.as_ptr(), first);
        }
        assert_eq!(cache.get(line, 100).pieces.len(), 5000);
        assert_eq!(cache.get(line, 50).pieces.len(), 10_000);
        assert_eq!(cache.0.len(), 1);
        t.write("\r中中中a", Ink::Output, true, 10);
        let line = t.buffer.shared_row(0).unwrap();
        let prepared = cache.get(line, 4);
        assert_eq!(prepared.segment_of(6), 1);
        assert_eq!(prepared.segment(1, line.text.len()), (6, 10));
        assert_eq!(cache.0.len(), 1);
    }
    #[test]
    fn wrapped_or_scrolled_prompt_reserves_visible_input_space() {
        assert!(!prompt_fits(3000. * 8.4, 920., 8.4));
        assert!(!prompt_fits(916., 920., 8.4));
        assert!(!prompt_fits(-12., 920., 8.4));
        assert!(prompt_fits(50., 920., 8.4));
    }
    #[test]
    fn search_prefills_long_single_lines_and_keeps_an_edited_query_on_refocus() {
        let (mut state, _rx) = lifecycle_state();
        let needle = "中文😀".repeat(256);
        let line = format!("AA{needle}ZZ\nsecond");
        let t = &mut state.tabs[0];
        t.write(&line, Ink::Output, false, 20);
        let start = Position { row: 0, byte: 2 };
        t.selection = Some((Position { row: 0, byte: 2 + needle.len() }, start));
        state.open_search();
        assert_eq!(state.query, needle);
        state.query = "edited".into();
        let epoch = state.search_epoch;
        state.open_search();
        assert_eq!(state.query, "edited");
        assert_eq!(state.search_epoch, epoch);
        state.dismiss_search();
        state.tabs[0].selection = Some((start, Position { row: 1, byte: 6 }));
        state.open_search();
        assert_eq!(state.query, "edited");
    }
    #[test]
    fn search_edit_ctrl_a_selects_all_utf16_units_and_replaces_only_the_query() {
        // A message-only window has no desktop surface. SetKeyboardState acts
        // only on this test thread's queue, never on the user's keyboard.
        let text = "调试😀".repeat(17_000);
        unsafe {
            let h = CreateWindowExW(
                0, w!("EDIT"), w!(""), WS_CHILD | ES_AUTOHSCROLL as u32,
                0, 0, 120, 24, HWND_MESSAGE, QUERY as HMENU, GetModuleHandleW(null()), null(),
            );
            assert!(!h.is_null());
            assert_ne!(SetWindowSubclass(h, Some(edit_proc), QUERY, 0), 0);
            SendMessageW(h, EM_SETLIMITTEXT, EDIT_LIMIT, 0);
            let edits = Edits { query: h, ..Edits::default() };
            SendMessageW(h, EM_REPLACESEL, 1, wide(&text).as_ptr() as LPARAM);
            assert_eq!(edits.text(QUERY), text);
            let mut original = [0u8; 256];
            assert_ne!(GetKeyboardState(original.as_mut_ptr()), 0);
            let mut keys = [0u8; 256];
            keys[VK_CONTROL as usize] = 0x80;
            assert_ne!(SetKeyboardState(keys.as_ptr()), 0);
            SendMessageW(h, WM_KEYDOWN, b'A' as usize, 0);
            SendMessageW(h, WM_CHAR, 1, 0);
            assert_ne!(SetKeyboardState(original.as_ptr()), 0);
            let (mut begin, mut end) = (0u32, 0u32);
            SendMessageW(h, EM_GETSEL, &mut begin as *mut _ as WPARAM, &mut end as *mut _ as LPARAM);
            SendMessageW(h, WM_CHAR, b'Z' as usize, 0);
            let replacement = edits.text(QUERY);
            DestroyWindow(h);
            assert_eq!((begin, end), (0, text.encode_utf16().count() as u32));
            assert_eq!(replacement, "Z");
        }
    }
    #[test]
    fn search_shortcuts_toggle_only_in_search_and_do_not_consume_altgr() {
        let (mut state, _rx) = lifecycle_state();
        state.search_open = true;
        let mut original = [0u8; 256];
        let mut keys = [0u8; 256];
        keys[VK_MENU as usize] = 0x80;
        unsafe {
            assert_ne!(GetKeyboardState(original.as_mut_ptr()), 0);
            assert_ne!(SetKeyboardState(keys.as_ptr()), 0);
        }
        let toggled = [b'C', b'W', b'X'].map(|k| state.key(QUERY, k as u16));
        let input = state.key(INPUT, b'C' as u16);
        keys[VK_CONTROL as usize] = 0x80;
        unsafe { assert_ne!(SetKeyboardState(keys.as_ptr()), 0) };
        let altgr = state.key(QUERY, b'X' as u16);
        unsafe { assert_ne!(SetKeyboardState(original.as_ptr()), 0) };
        assert_eq!(toggled, [true; 3]);
        assert!(state.flags.case && state.flags.word && state.flags.regex);
        assert!(!input && !altgr);
        assert_eq!(search_toggle(VK_F8), None);
        assert!(search_syschar(b'x' as WPARAM));
    }
    #[test]
    fn search_count_fits_before_navigation_even_at_the_result_limit() {
        let (mut state, _rx) = lifecycle_state();
        state.search_open = true;
        state.query = "needle".into();
        assert_eq!(state.search_count(), "无匹配");
        state.matches.resize(150_000, Match { row: 0, start: 0, end: 6 });
        state.match_cursor = Some(149_999);
        assert_eq!(state.search_count(), "150000/150000");
        let mut renderer = Renderer::new().unwrap();
        let frame = crate::badge::Surface::new(1280, 150).unwrap();
        for s in [0.9, 1., 1.25, 1.5] {
            state.scale = s;
            state.hits.clear();
            let width = paint::text_width(&renderer.layout(
                &state.search_count(), 12. * s, false, 200. * s, 26. * s,
            ).unwrap());
            renderer.draw(frame.dc(), 1280, 150, |c| {
                state.draw_search(c, Rect::new(0., 0., 640. * s, 60. * s));
            }).unwrap();
            assert!(state.anchor("prev").x >= state.anchor("regex").right() + 11. * s + width);
            assert!(state.anchor("next").right() <= state.anchor("dismiss").x);
        }
    }
    #[test]
    fn search_reveals_the_match_in_filtered_frozen_and_unwrapped_output() {
        let (mut state, _rx) = lifecycle_state();
        state.search_open = true;
        state.query = "NEEDLE".into();
        state.viewport = Rect::new(0., 0., 822., 200.);
        state.view_rows = 8;
        state.advance = 8.;
        let t = &mut state.tabs[0];
        t.write(
            &format!("other\n{}NEEDLE", "X".repeat(3000)),
            Ink::Output,
            true,
            20,
        );
        t.paused = Some(t.buffer.clone());
        t.write("\rreplaced", Ink::Output, true, 20);
        state.matches.push(Match {
            row: 1,
            start: 3000,
            end: 3006,
        });
        state.match_cursor = Some(0);
        state.prefs.wrap = true;
        state.flags.filter = true;
        state.reveal_match();
        assert_eq!(state.layout.at(state.tabs[0].top + 4), Some((1, 30)));
        assert!(!state.tabs[0].follow);
        state.prefs.wrap = false;
        state.flags.filter = false;
        state.reveal_match();
        let left = state.tabs[0].left;
        assert!(left > 0. && left <= 24000. && left + 793. >= 24048.);
    }
    #[test]
    fn async_matches_ignore_a_rewritten_progress_line_even_with_the_same_length() {
        let (mut state, _rx) = lifecycle_state();
        let t = &mut state.tabs[0];
        t.write("abc\nabc", Ink::Output, true, 20);
        let tail = Arc::downgrade(t.buffer.shared_row(1).unwrap());
        t.write("\r中", Ink::Output, true, 20);
        state
            .search_tx
            .send(SearchResult {
                epoch: state.search_epoch,
                tab: 1,
                tail: Some((1, tail)),
                matches: Ok(vec![
                    Match {
                        row: 0,
                        start: 0,
                        end: 3,
                    },
                    Match {
                        row: 1,
                        start: 0,
                        end: 3,
                    },
                ]),
                jump: false,
            })
            .unwrap();
        state.search_result();
        assert_eq!(state.matches.len(), 1);
        assert_eq!(state.current_match().unwrap().row, 0);
    }

    #[test]
    #[ignore = "Win32 drawing and retained-log benchmark; run in release with --nocapture"]
    fn benchmark_wrapped_output_and_capped_append() {
        // Exercise the same Direct2D, DirectWrite and BitBlt path as WM_PAINT
        // without creating a visible window or borrowing a user's terminal.
        let mut renderer = Renderer::new().unwrap();
        let frame = crate::badge::Surface::new(980, 300).unwrap();
        let (mut state, _rx) = lifecycle_state();
        state.prefs.wrap = true;
        for bytes in [100, 10_000, 100_000, 500_000] {
            state.tabs[0].buffer.clear();
            state.tabs[0].write(&"X".repeat(bytes), Ink::Output, true, 100);
            let mut samples = Vec::with_capacity(9);
            for i in 0..12 {
                let start = Instant::now();
                renderer
                    .draw(frame.dc(), 980, 300, |c| state.render(c, 980, 300))
                    .unwrap();
                unsafe {
                    GdiFlush();
                }
                if i >= 3 {
                    samples.push(start.elapsed());
                }
                assert_eq!(state.visible.last().map(|v| v.end), Some(bytes));
            }
            samples.sort_unstable();
            println!(
                "980x300 wrap {bytes} B, median of 9 redraws = {:.3} ms ({} visible rows)",
                samples[4].as_secs_f64() * 1000.,
                state.visible.len(),
            );
        }

        const WARM: usize = 32;
        const RUNS: usize = 2000;
        for limit in [10_000, 100_000, 1_000_000] {
            let mut b = Buffer::default();
            b.rows.reserve_exact(limit + 1);
            // Materialize each evicted line independently. Share only the
            // untouched middle of the deque to keep test memory under control.
            b.write(&"log\n".repeat(WARM + RUNS), Ink::Output, true, limit);
            let filler = b.rows.back().unwrap().clone();
            b.rows.resize(limit - 1, filler);
            // A final equal-width row establishes the real maximum candidate.
            b.write("log\n", Ink::Output, true, limit);
            for _ in 0..WARM {
                b.write("log\n", Ink::Output, true, limit);
            }
            let start = Instant::now();
            for _ in 0..RUNS {
                b.write("log\n", Ink::Output, true, limit);
            }
            let elapsed = start.elapsed();
            assert_eq!((b.rows.len(), b.base, b.max_cells), (limit, WARM + RUNS, 3));
            println!(
                "{limit} retained rows, mean append + trim of {RUNS} lines = {:.6} ms/line",
                elapsed.as_secs_f64() * 1000. / RUNS as f64,
            );
        }
    }
}
