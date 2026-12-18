//! Native console storage. Finished rows are shared by paused snapshots.
use regex::Regex;
use std::{
    collections::VecDeque,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthChar;

// Line counts alone cannot bound a stream that never prints a newline.
// Budget content and ANSI runs, independent of the user's row limit.
const LINE_BUDGET: usize = 4 * 1024 * 1024;
const BUFFER_BUDGET: usize = 128 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ink {
    Output,
    Error,
    Input,
    Ansi(u8),
}
impl Ink {
    pub fn name(self) -> String {
        match self {
            Self::Output => "output".into(),
            Self::Error => "stderr".into(),
            Self::Input => "input".into(),
            Self::Ansi(n) => format!("ansi-{n}"),
        }
    }
}
#[derive(Clone, Debug)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub ink: Ink,
}
#[derive(Clone, Debug)]
pub struct Line {
    pub text: String,
    pub ink: Ink,
    pub spans: Vec<Span>,
    pub cells: usize,
}
impl Line {
    fn payload(&self) -> usize {
        self.text.len() + self.spans.len() * size_of::<Span>()
    }
    fn bound_tail(&mut self, budget: usize) -> bool {
        if self.payload() <= budget {
            return false;
        }
        // Discard in blocks, so appending a byte to a full line doesn't
        // cause a multi-megabyte memmove on every write.
        let mut cut = self.text.len().saturating_sub(budget / 2);
        let excess = self
            .spans
            .len()
            .saturating_sub(budget / 4 / size_of::<Span>());
        if excess > 0 {
            cut = cut.max(self.spans[excess - 1].end);
        }
        let cut = self.text.ceil_char_boundary(cut);
        self.text.drain(..cut);
        self.spans.retain_mut(|s| {
            if s.end <= cut {
                return false;
            }
            s.start = s.start.saturating_sub(cut);
            s.end -= cut;
            true
        });
        self.text.shrink_to_fit();
        self.spans.shrink_to_fit();
        self.cells = cells(&self.text, 0);
        true
    }
    fn new(ink: Ink) -> Self {
        Self {
            text: String::new(),
            ink,
            spans: Vec::new(),
            cells: 0,
        }
    }
    fn push(&mut self, s: &str, ink: Ink) {
        let start = self.text.len();
        self.text.push_str(s);
        self.cells += cells(s, self.cells);
        if ink != self.ink {
            if let Some(last) = self
                .spans
                .last_mut()
                .filter(|r| r.end == start && r.ink == ink)
            {
                last.end = self.text.len();
            } else {
                self.spans.push(Span {
                    start,
                    end: self.text.len(),
                    ink,
                });
            }
        }
    }
    fn backspace(&mut self) {
        self.text.pop();
        let end = self.text.len();
        self.spans.retain(|r| r.start < end);
        if let Some(last) = self.spans.last_mut() {
            last.end = last.end.min(end);
        }
        self.cells = cells(&self.text, 0);
    }
}
fn char_cells(c: char, col: usize) -> usize {
    if c == '\t' {
        4 - col % 4
    } else {
        c.width().unwrap_or(0)
    }
}
pub fn cells(s: &str, from: usize) -> usize {
    s.chars().fold(from, |col, c| col + char_cells(c, col)) - from
}
/// Byte ranges of visual rows, including an empty logical row.
pub fn segments(s: &str, columns: usize) -> Vec<(usize, usize)> {
    let columns = columns.max(1);
    let mut result = Vec::new();
    let (mut start, mut col) = (0, 0);
    for (i, c) in s.char_indices() {
        let width = char_cells(c, col);
        if col + width > columns && i > start {
            result.push((start, i));
            start = i;
            col = 0;
        }
        col += char_cells(c, col);
    }
    result.push((start, s.len()));
    result
}

#[derive(Clone, Default)]
pub struct Buffer {
    pub rows: VecDeque<Arc<Line>>,
    pub base: usize,
    pub max_cells: usize,
    pub partial: bool,
    pub revision: u64,
    pub budget_trimmed: bool,
    finished_bytes: usize,
    // Decreasing widths of finished rows. The mutable tail is tracked
    // separately because carriage returns and backspaces can shrink it.
    widths: VecDeque<(usize, usize)>,
    pending_cr: bool,
    escape: [String; 2],
    ansi: [Option<u8>; 2],
}
impl Buffer {
    pub fn row(&self, id: usize) -> Option<&Line> {
        self.shared_row(id).map(Arc::as_ref)
    }
    pub fn shared_row(&self, id: usize) -> Option<&Arc<Line>> {
        self.rows.get(id.checked_sub(self.base)?)
    }
    pub fn last_id(&self) -> Option<usize> {
        self.rows.len().checked_sub(1).map(|i| self.base + i)
    }
    pub fn trim(&mut self, limit: usize) -> usize {
        self.trim_to(limit, BUFFER_BUDGET)
    }
    fn trim_to(&mut self, limit: usize, budget: usize) -> usize {
        let tail = if self.partial {
            self.rows.back().map_or(0, |r| r.payload())
        } else {
            0
        };
        let mut count = 0;
        while self.rows.len() > limit.max(1)
            || (self.rows.len() > 1 && self.finished_bytes + tail > budget)
        {
            if self.rows.len() <= limit.max(1) {
                self.budget_trimmed = true;
            }
            let old = self.rows.pop_front().unwrap();
            self.finished_bytes = self.finished_bytes.saturating_sub(old.payload());
            count += 1;
        }
        if count > 0 {
            self.base += count;
            self.revision += 1;
            while self.widths.front().is_some_and(|&(id, _)| id < self.base) {
                self.widths.pop_front();
            }
        }
        self.max_cells = self.widths.front().map_or(0, |&(_, width)| width);
        if self.partial
            && let Some(last) = self.rows.back()
        {
            self.max_cells = self.max_cells.max(last.cells);
        }
        count
    }
    pub fn clear(&mut self) {
        let revision = self.revision + 1;
        *self = Self {
            revision,
            ..Self::default()
        };
    }
    pub fn write(&mut self, text: &str, kind: Ink, interpret: bool, limit: usize) {
        let stream = usize::from(kind == Ink::Error);
        let mut source = std::mem::take(&mut self.escape[stream]);
        source.push_str(text);
        let mut rest = source.as_str();
        while !rest.is_empty() {
            let index = rest
                .find(['\x1b', '\r', '\n', '\x08'])
                .unwrap_or(rest.len());
            if index > 0 {
                let ink = if interpret {
                    self.ansi[stream].map_or(kind, Ink::Ansi)
                } else {
                    kind
                };
                self.append(&rest[..index], ink);
                rest = &rest[index..];
                continue;
            }
            let b = rest.as_bytes();
            match b[0] {
                b'\x1b' => {
                    let end = match b.get(1) {
                        Some(b'[') => b[2..]
                            .iter()
                            .position(|c| (0x40..=0x7e).contains(c))
                            .map(|i| i + 3),
                        Some(b']') => rest
                            .find('\x07')
                            .map(|i| i + 1)
                            .or_else(|| rest.find("\x1b\\").map(|i| i + 2)),
                        Some(_) => Some(1),
                        None => None,
                    };
                    let Some(end) = end else {
                        // Do not allow malformed escapes to retain an unbounded stream.
                        if rest.len() <= 8192 {
                            self.escape[stream].push_str(rest);
                        }
                        break;
                    };
                    if b.get(1) == Some(&b'[') && b[end - 1] == b'm' {
                        for value in rest[2..end - 1].split(';') {
                            match value.parse::<u8>().unwrap_or(0) {
                                0 | 39 => self.ansi[stream] = None,
                                n @ 30..=37 => self.ansi[stream] = Some(n - 30),
                                n @ 90..=97 => self.ansi[stream] = Some(n - 90 + 8),
                                _ => {}
                            }
                        }
                    }
                    rest = &rest[end..];
                }
                b'\r' => {
                    self.pending_cr = true;
                    rest = &rest[1..];
                }
                b'\n' => {
                    if !self.partial {
                        self.rows.push_back(Arc::new(Line::new(kind)));
                    }
                    let done = self.rows.back().unwrap();
                    let width = done.cells;
                    self.finished_bytes += done.payload();
                    while self.widths.back().is_some_and(|&(_, w)| w <= width) {
                        self.widths.pop_back();
                    }
                    self.widths
                        .push_back((self.base + self.rows.len() - 1, width));
                    self.partial = false;
                    self.pending_cr = false;
                    rest = &rest[1..];
                }
                b'\x08' => {
                    if self.partial
                        && let Some(line) = self.rows.back_mut()
                    {
                        Arc::make_mut(line).backspace();
                    }
                    rest = &rest[1..];
                }
                _ => unreachable!(),
            }
        }
        self.revision += 1;
        self.trim(limit);
    }
    fn append(&mut self, text: &str, ink: Ink) {
        if self.pending_cr && self.partial {
            self.rows.pop_back();
            self.partial = false;
        }
        self.pending_cr = false;
        if !self.partial {
            self.rows.push_back(Arc::new(Line::new(ink)));
            self.partial = true;
        }
        let line = Arc::make_mut(self.rows.back_mut().unwrap());
        line.push(text, ink);
        self.budget_trimmed |= line.bound_tail(LINE_BUDGET);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Position {
    pub row: usize,
    pub byte: usize,
}
#[derive(Clone, Copy, Default)]
pub struct SearchFlags {
    pub case: bool,
    pub word: bool,
    pub regex: bool,
    pub filter: bool,
}
#[derive(Clone, Copy, Debug)]
pub struct Match {
    pub row: usize,
    pub start: usize,
    pub end: usize,
}
pub fn find(
    rows: &[Arc<Line>],
    base: usize,
    query: &str,
    flags: SearchFlags,
) -> Result<Vec<Match>, String> {
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let pattern = if flags.regex {
        query.to_owned()
    } else {
        regex::escape(query)
    };
    let regex = fancy_regex::RegexBuilder::new(&pattern)
        .case_insensitive(!flags.case)
        .backtrack_limit(500_000)
        .build()
        .map_err(|e| e.to_string())?;
    let mut matches = Vec::new();
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let start = Instant::now();
    for (i, line) in rows.iter().enumerate() {
        if i % 128 == 0 && start.elapsed() > Duration::from_millis(2300) {
            return Err("搜索超时".into());
        }
        for m in regex.find_iter(&line.text) {
            let m = m.map_err(|e| e.to_string())?;
            if m.start() == m.end() {
                continue;
            }
            if flags.word
                && (line.text[..m.start()].chars().next_back().is_some_and(word)
                    || line.text[m.end()..].chars().next().is_some_and(word))
            {
                continue;
            }
            matches.push(Match {
                row: base + i,
                start: m.start(),
                end: m.end(),
            });
            if matches.len() >= 150_000 {
                return Ok(matches);
            }
        }
    }
    Ok(matches)
}

#[derive(Clone, Debug)]
pub struct Link {
    pub start: usize,
    pub end: usize,
    pub target: String,
    pub line: u32,
}
static PY_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)File "([^"\r\n]+\.py[wi]?)", line (\d+)|((?:[a-z]:[\\/]|\.{0,2}/)[^\r\n:"<>|]+?\.py[wi]?):(\d+)\b"#).unwrap()
});
static URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)https?://[^\s<>"'\u{3000}-\u{303f}\u{4e00}-\u{9fff}]+"#).unwrap()
});
pub fn links(text: &str) -> Vec<Link> {
    let mut result: Vec<_> = PY_LINK
        .captures_iter(text)
        .filter_map(|c| {
            let m = c.get(0)?;
            Some(Link {
                start: m.start(),
                end: m.end(),
                target: c.get(1).or_else(|| c.get(3))?.as_str().into(),
                line: c.get(2).or_else(|| c.get(4))?.as_str().parse().ok()?,
            })
        })
        .collect();
    let python_count = result.len();
    for m in URL.find_iter(text) {
        let url = m.as_str().trim_end_matches(['.', ',', ';', ':', ')', ']']);
        // Each regex yields sorted, non-overlapping matches. Only the next
        // Python link could overlap this URL.
        let python = &result[..python_count];
        let next = python.partition_point(|l| l.end <= m.start());
        if python
            .get(next)
            .is_none_or(|l| m.start() + url.len() <= l.start)
        {
            result.push(Link {
                start: m.start(),
                end: m.start() + url.len(),
                target: url.into(),
                line: 0,
            });
        }
    }
    result.sort_by_key(|l| l.start);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partial_ansi_cr_pause_and_rollover() {
        let mut b = Buffer::default();
        b.write("进度 1\r进度 2\n\x1b[3", Ink::Output, true, 3);
        b.write("1m失败\x1b[0m\n尾", Ink::Output, true, 3);
        assert_eq!(b.rows[0].text, "进度 2");
        let frozen = b.clone();
        b.write("部\n第四行\n", Ink::Output, true, 3);
        assert_eq!(frozen.rows.back().unwrap().text, "尾");
        assert_eq!(b.rows.back().unwrap().text, "第四行");
        assert_eq!(b.base, 1);
        let mut a = Buffer::default();
        a.write("a\x1b[3", Ink::Output, true, 100);
        // Separate stdout/stderr escape streams must not contaminate each other.
        a.write("stderr\n", Ink::Error, true, 100);
        a.write("1m红\x1b[0m绝", Ink::Output, true, 100);
        assert_eq!(a.rows[0].spans[0].ink, Ink::Error);
        assert_eq!(a.rows[1].spans[0].ink, Ink::Output);
        assert_eq!(a.rows[1].ink, Ink::Ansi(1));
    }
    #[test]
    fn unicode_search_and_links() {
        let mut b = Buffer::default();
        b.write(
            "你好 test TEST testing\nFile \"C:\\a.py\", line 7\nhttps://example.com.\n",
            Ink::Output,
            true,
            100,
        );
        let input: Vec<_> = b.rows.iter().cloned().collect();
        let flags = SearchFlags {
            word: true,
            ..SearchFlags::default()
        };
        assert_eq!(find(&input, 0, "test", flags).unwrap().len(), 2);
        assert_eq!(
            find(
                &input,
                0,
                r"test(?=ing)",
                SearchFlags {
                    regex: true,
                    ..SearchFlags::default()
                }
            )
            .unwrap()
            .len(),
            1
        );
        assert_eq!(links(&b.rows[1].text)[0].line, 7);
        assert_eq!(links(&b.rows[2].text)[0].target, "https://example.com");
        assert_eq!(segments("ab你好cd", 4), vec![(0, 5), (5, 10)]);
    }
    #[test]
    fn large_retention_and_pause_snapshot() {
        let mut b = Buffer::default();
        let text = (0..105_000)
            .map(|i| format!("row {i:06}\n"))
            .collect::<String>();
        b.write(&text, Ink::Output, true, 100_000);
        assert_eq!(b.base, 5_000);
        assert_eq!(b.rows.len(), 100_000);
        let frozen = b.clone();
        b.write("new\n", Ink::Output, true, 100_000);
        assert_eq!(b.base, 5_001);
        assert_eq!(frozen.base, 5_000);
        assert_eq!(frozen.rows.front().unwrap().text, "row 005000");
        let rows = frozen.rows.iter().cloned().collect::<Vec<_>>();
        assert_eq!(
            find(&rows, frozen.base, "row 104999", SearchFlags::default()).unwrap()[0].row,
            104_999
        );
    }
    #[test]
    fn byte_guard_preserves_utf8_and_ansi_across_paused_snapshots() {
        let mut b = Buffer::default();
        b.write("1234\nabcdef\n尾", Ink::Output, true, 12);
        let frozen = b.clone();
        assert_eq!(b.trim_to(12, 9), 1);
        assert!(b.budget_trimmed && !frozen.budget_trimmed);
        assert_eq!((b.finished_bytes, b.max_cells), (6, 6));
        b.write("\rOK\n", Ink::Output, true, 12);
        assert_eq!(b.finished_bytes, 8);
        let mut line = Line::new(Ink::Output);
        line.push(&"中".repeat(90), Ink::Output);
        line.push("最后", Ink::Error);
        assert!(line.bound_tail(256));
        assert_eq!(line.payload() <= 256, true);
        assert_eq!(&line.text[line.spans[0].start..line.spans[0].end], "最后");
        assert_eq!(line.cells, cells(&line.text, 0));
        let mut flood = Buffer::default();
        flood.write(&"中".repeat(LINE_BUDGET / 3 + 100), Ink::Output, true, 100);
        assert!(flood.budget_trimmed && flood.rows[0].payload() <= LINE_BUDGET);
        flood.write("\rOK\n", Ink::Output, true, 100);
        assert_eq!(flood.max_cells, 2);
        flood.clear();
        assert!(!flood.budget_trimmed);
    }
    #[test]
    fn fixed_width_rollover_has_a_single_maximum_candidate() {
        let mut b = Buffer::default();
        b.write(&"log\n".repeat(20_000), Ink::Output, true, 10_000);
        for _ in 0..500 {
            b.write("log\n", Ink::Output, true, 10_000);
            assert_eq!(b.widths.len(), 1);
            assert_eq!(b.max_cells, 3);
        }
        assert_eq!(b.base, 10_500);
    }
    #[test]
    fn maximum_width_tracks_overwrite_backspace_pause_and_eviction() {
        let mut b = Buffer::default();
        b.write("abcd\n", Ink::Output, true, 3);
        b.write(&"x".repeat(2000), Ink::Output, true, 3);
        assert_eq!(b.max_cells, 2000);
        let paused = b.clone();
        b.write("\rOK", Ink::Output, true, 3);
        assert_eq!(b.max_cells, 4);
        assert_eq!(paused.max_cells, 2000);
        b.write("\n中\t1234", Ink::Output, true, 3);
        assert_eq!(b.max_cells, 8);
        b.write("\x08\x08", Ink::Output, true, 3);
        assert_eq!(b.max_cells, 6);
        b.write("\rZ\n\n", Ink::Output, true, 3);
        assert_eq!(b.max_cells, 2);
        b.trim(2);
        assert_eq!(b.max_cells, 1);
        b.trim(1);
        assert_eq!(b.max_cells, 0);
        b.clear();
        assert!(b.widths.is_empty());
    }
    #[test]
    fn width_matches_retained_rows_across_chunk_boundaries() {
        let mut b = Buffer::default();
        let chunks = [
            "a", "b\r", "\n", "中文\t", "\r", "ok", "\x08", "\n\n", "12345\n", "\rZ",
        ];
        for i in 0..500 {
            b.write(chunks[i % chunks.len()], Ink::Output, true, 1 + i % 9);
            let expected = b.rows.iter().map(|l| l.cells).max().unwrap_or(0);
            assert_eq!(b.max_cells, expected, "chunk {i}");
        }
    }
}
