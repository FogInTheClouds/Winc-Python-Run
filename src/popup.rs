//! Winc's context menu is painted inside the owner, not a native popup
//! window. Give the underlying menu its actual pixels AND hit tests back.
//! No global mouse hooks, simulated clicks, saved frames or copied menu text.
use crate::{badge::Surface, host};
use std::{
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::Win32::{Foundation::HWND, Graphics::Gdi::*};

// Flush with Winc's status bar. Leaving even a few editor pixels visible
// here leaks preview text and the divider of a split Markdown document.
pub const STATUS_HEIGHT: i32 = 26;

// The host slides independently of the Run viewport. Never expose its
// terminal buttons or tab pixels through the Run header. In a maximized
// layout only Winc's system buttons need to stay visible and clickable.
fn system_buttons(width: i32, inset: i32, [right, header]: [i32; 2]) -> Option<[i32; 3]> {
    (right > 0 && header > 0).then_some([(width - right).max(0), width, inset + header - 1])
}

#[derive(Default)]
pub struct Cutout {
    controls: [i32; 2],
    last: Option<Instant>,
    moved: Option<Instant>,
    applied: Option<[i32; 6]>,
    root: Option<MenuBounds>,
    children: Vec<Submenu>,
    applied_children: Vec<[i32; 4]>,
    search: Option<MenuBounds>,
    applied_search: Option<[i32; 4]>,
    status: Option<StatusGap>,
    measuring_since: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MenuBounds {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    stroke: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SubmenuEdge {
    x: i32,
    first: i32,
    last: i32,
    to_right: bool,
}

#[derive(Clone, Copy, Debug)]
struct Submenu {
    edge: SubmenuEdge,
    bounds: MenuBounds,
    measured: bool,
}

fn distance(a: u32, b: u32) -> i32 {
    [0, 8, 16]
        .into_iter()
        .map(|s| (((a >> s) & 255) as i32 - ((b >> s) & 255) as i32).abs())
        .max()
        .unwrap()
}

// Winc paints Find in Files in the same surface as the editor. Its movable,
// resizable card is much wider than a menu. Check the outline and both edges
// of the inset search field in a single exposed column before sampling a row.
fn search_tops(pixels: &[u32], scale: f64) -> impl Iterator<Item = i32> + '_ {
    let px = |v: f64| (v * scale).round() as usize;
    let d = px(2.).max(2);
    let a = px(50.);
    let b = px(79.);
    let stroke = move |i: usize| {
        distance(pixels[i], pixels[i - d]) >= 5 && distance(pixels[i], pixels[i + d]) >= 5
    };
    (d..pixels.len().saturating_sub(b + d + 1))
        .filter(move |&i| {
            // A glyph behind the top shadow may match one of the samples.
            if distance(pixels[i], pixels[i + d]) < 5
                || (distance(pixels[i], pixels[i - d]) < 5
                    && distance(pixels[i], pixels[i - 1]) < 5)
            {
                return false;
            }
            // Opening the file filter takes focus from the search field.
            // Its highlighted outline then becomes a solid contrasting fill.
            let filled = distance(pixels[i + a + d], pixels[i + b - d]) <= 4
                && distance(pixels[i + a - d], pixels[i + b + d]) <= 4
                && distance(pixels[i + a - d], pixels[i + a + d]) >= 5;
            filled
                || (i + a - 1..=i + a + 1).any(|upper| {
                    stroke(upper)
                        && (i + b - 1..=i + b + 1).any(|lower| {
                            stroke(lower) && distance(pixels[upper], pixels[lower]) <= 4
                        })
                })
        })
        .map(|i| i as i32)
}

fn search_span(row: &[u32], x: i32, scale: f64) -> Option<[i32; 2]> {
    let px = |v: f64| (v * scale).round() as i32;
    let w = row.len() as i32;
    let color = row[x as usize];
    let mut l = x;
    let mut r = x;
    while l > 0 && distance(row[(l - 1) as usize], color) == 0 {
        l -= 1;
    }
    while r + 1 < w && distance(row[(r + 1) as usize], color) == 0 {
        r += 1;
    }
    // The horizontal stroke starts one corner radius inside each side.
    // Reject title dividers, full-width editor rules and ordinary menus.
    let radius = px(12.);
    (l > radius && r + radius < w && r - l >= px(400.).min(w - px(54.)))
        .then_some([l - radius, r + radius])
}

fn search_dialog(
    owner: HWND,
    [w, h]: [i32; 2],
    seam: i32,
    scale: f64,
    old: Option<MenuBounds>,
) -> Option<MenuBounds> {
    let px = |v: f64| (v * scale).round() as i32;
    if w < px(240.) || seam < px(84.) {
        return None;
    }
    let mid = old
        .map_or(w / 2, |m| (m.left + m.right + 1) / 2)
        .clamp(0, w - 1);
    let mut column = Surface::sample(owner, mid, 0, 1, seam.min(h))?;
    for top in search_tops(column.pixels(), scale).take(6) {
        let mut row = Surface::sample(owner, 0, top, w, 1)?;
        let Some([left, right]) = search_span(row.pixels(), mid, scale) else {
            continue;
        };
        let stroke = row.pixels()[mid as usize] & 0xffffff;
        // The first frame can see only the header. Winc initially clamps
        // this card to 360..600 units and leaves 26 units below it.
        let initial = (h - px(96.)).clamp(px(360.), px(600.));
        let mut bottom = (top + initial + px(1.)).min(h - 1);
        if let Some(m) = old {
            // Follow a dragged bottom edge inside the previous cutout. A
            // straight side reaching the clip means the user enlarged it.
            let start = top + px(20.);
            let edge = px(3.).max(2);
            let width = px(24.);
            let end = (m.bottom + px(2.) + 1).max(seam).min(h);
            if let Some(mut side) = Surface::sample(owner, left - edge, start, width, end - start) {
                let data = side.pixels();
                let at = |x: i32, y: i32| data[((y - start) * width + x) as usize];
                for x in 0..=edge * 2 {
                    let stop = (start..end)
                        .find(|&y| distance(at(x, y), stroke) != 0)
                        .unwrap_or(end);
                    if stop - start < px(200.) {
                        continue;
                    }
                    if stop == end {
                        bottom = h - 1;
                    } else if let Some(y) = (stop + px(5.)..(stop + px(16.)).min(end))
                        .find(|&y| distance(at(width - 1, y), stroke) == 0)
                    {
                        bottom = y;
                    } else if stop + px(16.) >= end {
                        bottom = (stop + px(13.)).min(h - 1);
                    }
                    break;
                }
            }
        }
        return Some(MenuBounds {
            left,
            top,
            right,
            bottom,
            stroke,
        });
    }
    None
}

fn edges(data: &[u32], width: i32, y: i32, scale: f64) -> Vec<(i32, i32, u32)> {
    let px = |n: f64| (n * scale).round() as i32;
    let at = |x: i32, dy: i32| data[((y + dy) * width + x) as usize] & 0xffffff;
    let mut starts = Vec::new();
    let mut pairs = Vec::new();
    let d = px(2.).max(2);
    let min = px(155.);
    let max = px(430.);
    for x in d * 2..width - d * 2 {
        let border = at(x, 0);
        let l = at(x - d, 0);
        let r = at(x + d, 0);
        // A one-pixel stroke separating the fill and the outer shadow.
        if distance(l, border) < 5
            || distance(r, border) < 5
            || distance(border, at(x, -d)) > 3
            || distance(border, at(x, d)) > 3
        {
            continue;
        }
        // Shortcut glyphs (notably F11) can have the same color as the
        // outline for several rows. Require an uninterrupted vertical edge,
        // allowing for a rounded corner on either end of the sampled band.
        let height = data.len() as i32 / width;
        let mut first = y - d;
        let mut last = y + d;
        while first > 0 && distance(at(x, first - y - 1), border) <= 4 {
            first -= 1;
        }
        while last + 1 < height && distance(at(x, last - y + 1), border) <= 4 {
            last += 1;
        }
        if last - first + 1 < px(14.) {
            continue;
        }
        let consistent = |dx| {
            [-d, d]
                .into_iter()
                .all(|dy| distance(at(x + dx, dy), at(x + dx, 0)) < 4)
        };
        if consistent(-d) {
            for &(left, fill, stroke) in starts.iter().rev() {
                let width = x - left;
                if width > max {
                    break;
                }
                if width >= min && distance(fill, l) <= 3 && distance(stroke, border) <= 6 {
                    pairs.push((left, x, border));
                }
            }
        }
        if consistent(d) {
            starts.push((x, r, border))
        }
    }
    pairs
}

fn corner_matches_side(data: &[u32], sw: i32, border: u32, scale: f64, right: bool) -> bool {
    let px = |n: f64| (n * scale).round() as i32;
    let at = |dx: i32, dy: i32| {
        let x = if right { sw - 1 - dx } else { dx };
        data[((sw - 1 - dy) * sw + x) as usize]
    };
    (px(12.)..px(25.)).all(|i| distance(at(i, 0), border) <= 6 && distance(at(0, i), border) <= 6)
        && distance(at(px(3.), px(14.)), border) >= 5
}

#[cfg(test)]
fn corner_matches(data: &[u32], sw: i32, border: u32, scale: f64) -> bool {
    corner_matches_side(data, sw, border, scale, true)
}

fn detect(
    owner: HWND,
    width: i32,
    height: i32,
    seam: i32,
    scale: f64,
    expected: Option<[i32; 2]>,
) -> Option<MenuBounds> {
    let px = |n: f64| (n * scale).round() as i32;
    // Leave a full straight segment above a bottom corner even when
    // the popup overlaps the panel by a single pixel.
    let margin = px(26.);
    if seam < margin || seam + margin >= height || width < px(157.) {
        return None;
    }
    // A thin strip across the upper edge of the Run window is sufficient
    // to locate the two sides, even when the menu starts just above Run.
    let mut band = Surface::sample(owner, 0, seam - margin, width, 2 * margin + 1)?;
    let data = band.pixels();
    for y in [margin + px(10.), margin - px(15.), margin] {
        for (left, right, border) in edges(data, width, y, scale).into_iter().take(8) {
            if expected
                .is_some_and(|[l, r]| (l - left).abs() > px(22.) || (r - right).abs() > px(22.))
            {
                continue;
            }
            let sw = px(28.);
            let start = seam - margin;
            // Check for the same stroke across the bottom of the card. The
            // fixed margin is clear of text, icons, separators and selection.
            let mut side = Surface::sample(owner, left, start, sw, height - start)?;
            let pixels = side.pixels();
            let at = |x: i32, y: i32| pixels[(y * sw + x) as usize];
            let mut end = y;
            while end < height - start && distance(at(0, end), border) <= 5 {
                end += 1
            }
            let first = (end - px(1.)).max(margin);
            for row in first..(end + px(13.)).min(height - start) {
                if !(px(12.)..px(26.)).all(|x| distance(at(x, row), border) <= 6) {
                    continue;
                }
                let b = start + row;
                if b < seam {
                    continue;
                }
                // A real lower-right corner must turn from the horizontal
                // stroke into the matching right edge. In light themes the
                // shadow immediately below can have nearly the same color.
                // Validate each plausible row instead of trusting the last.
                let cx = right - sw + 1;
                let cy = b - sw + 1;
                let mut corner = Surface::sample(owner, cx, cy, sw, sw)?;
                if corner_matches_side(corner.pixels(), sw, border, scale, true)
                    || Surface::sample(owner, left, cy, sw, sw).is_some_and(|mut c| {
                        corner_matches_side(c.pixels(), sw, border, scale, false)
                    })
                {
                    return Some(MenuBounds {
                        left,
                        top: start,
                        right,
                        bottom: b,
                        stroke: border,
                    });
                }
            }
        }
    }
    None
}
// WS_CLIPCHILDREN keeps the editor from drawing underneath the WebView.
// Inspect the exposed area above the splitter before probing the two edges.
fn crossing(
    owner: HWND,
    width: i32,
    seam: i32,
    scale: f64,
    preferred: Option<[i32; 2]>,
) -> Option<[i32; 2]> {
    let px = |n: f64| (n * scale).round() as i32;
    let h = px(32.);
    if seam < h || width < px(158.) {
        return None;
    }
    let mut band = Surface::sample(owner, 0, seam - h, width, h)?;
    crossing_pixels(band.pixels(), width, h, scale, preferred)
}
fn crossing_pixels(
    data: &[u32],
    width: i32,
    h: i32,
    scale: f64,
    preferred: Option<[i32; 2]>,
) -> Option<[i32; 2]> {
    let px = |n: f64| (n * scale).round() as i32;
    let mut other = None;
    for row in [h - px(6.), h - px(14.)] {
        for (l, r, border) in edges(data, width, row, scale) {
            let at = |x, y| data[(y * width + x) as usize];
            let sides = |y| distance(at(l, y), border) < 5 && distance(at(r, y), border) < 5;
            // The last exposed scan line can already be inside both rounded
            // corners. In that case require the same inner fill on both sides.
            let inner = px(3.);
            if sides(h - 1)
                || (sides(h - px(10.))
                    && [(l + inner, l + px(16.)), (r - inner, r - px(16.))]
                        .into_iter()
                        .all(|(inside, end)| {
                            let fill = at(inside, row);
                            distance(fill, border) > 5 && distance(fill, at(end, h - 1)) <= 4
                        }))
            {
                let found = [l, r];
                if preferred.is_none_or(|[a, b]| (a - l).abs() <= px(4.) && (b - r).abs() <= px(4.))
                {
                    return Some(found);
                }
                other.get_or_insert(found);
            }
        }
    }
    if other.is_some() {
        return other;
    }
    // When the user right-clicks directly above Run, only the rounded
    // top of the menu may be exposed. Look for its long horizontal stroke.
    for y in (h - px(24.)).max(1)..h {
        let at = |x: i32, dy: i32| data[((y + dy) * width + x) as usize];
        let mut x = 0;
        while x < width - px(140.) {
            let stroke = at(x, 0);
            let start = x;
            x += 1;
            while x < width && distance(at(x, 0), stroke) < 3 {
                x += 1;
            }
            if x - start >= px(140.)
                && x - start <= px(420.)
                && start >= px(7.)
                && x < width - px(6.)
                && [start + px(16.), (start + x) / 2, x - px(16.)]
                    .into_iter()
                    .all(|xx| {
                        distance(at(xx, -1), stroke) > 8
                            && (y + 1 >= h || distance(at(xx, 1), stroke) > 5)
                    })
            {
                return Some([(start - px(13.)).max(0), (x + px(13.)).min(width - 1)]);
            }
        }
    }
    None
}

// The submenu overlaps its parent by a few pixels. Its near-side stroke
// is therefore already visible in the parent's cutout, even when the rest
// of the submenu is under Run. Identify that stroke without moving or
// closing the existing parent hole.
fn submenu_edge(
    owner: HWND,
    parent: MenuBounds,
    [w, h]: [i32; 2],
    seam: i32,
    scale: f64,
) -> Option<SubmenuEdge> {
    let px = |n: f64| (n * scale).round() as i32;
    let offset = px(2.).max(2);
    let tolerance = px(1.5).max(1);
    let inner = px(2.).max(1);
    let mut best: Option<SubmenuEdge> = None;
    for to_right in [true, false] {
        let anchor = if to_right {
            parent.right - offset
        } else {
            parent.left + offset
        };
        let start = (anchor - tolerance - inner).max(0);
        let end = (anchor + tolerance + inner + 1).min(w);
        let sw = end - start;
        let Some(mut band) = Surface::sample(owner, start, 0, sw, h) else {
            continue;
        };
        let pixels = band.pixels();
        let step = if to_right { inner } else { -inner };
        let at = |x: i32, y: i32| pixels[(y * sw + x - start) as usize];
        for x in (anchor - tolerance)..=(anchor + tolerance) {
            if x - inner < start
                || x + inner >= end
                || (to_right && x >= parent.right)
                || (!to_right && x <= parent.left)
            {
                continue;
            }
            let mut y = (parent.top - px(32.)).max(0);
            while y < h {
                if distance(at(x, y), parent.stroke) > 5 {
                    y += 1;
                    continue;
                }
                let first = y;
                while y < h && distance(at(x, y), parent.stroke) <= 5 {
                    y += 1;
                }
                let last = y - 1;
                if last - first + 1 < px(14.)
                    || last < seam - px(8.)
                    || first > parent.bottom + px(3.)
                {
                    continue;
                }
                let center = (first + last) / 2;
                let fill = at(x + step, center);
                let parent_side = if to_right { parent.right } else { parent.left };
                if (start..end).contains(&parent_side)
                    && distance(at(parent_side, center), parent.stroke) <= 5
                {
                    continue;
                }
                if distance(fill, parent.stroke) <= 5
                    || distance(at(x - step, center), parent.stroke) <= 5
                    || [first + (center - first) / 2, center + (last - center) / 2]
                        .into_iter()
                        .any(|row| distance(at(x + step, row), fill) > 5)
                {
                    continue;
                }
                let edge = SubmenuEdge {
                    x,
                    first,
                    last,
                    to_right,
                };
                if best.is_none_or(|old| last - first > old.last - old.first) {
                    best = Some(edge);
                }
            }
        }
    }
    best
}

fn measure_submenu(
    owner: HWND,
    edge: SubmenuEdge,
    [w, h]: [i32; 2],
    scale: f64,
) -> Option<MenuBounds> {
    let px = |n: f64| (n * scale).round() as i32;
    let middle = (edge.first + edge.last) / 2;
    let margin = px(9.).max(5);
    if middle < margin || middle + margin >= h {
        return None;
    }
    let mut band = Surface::sample(owner, 0, middle - margin, w, 2 * margin + 1)?;
    let (left, right, stroke) = edges(band.pixels(), w, margin, scale)
        .into_iter()
        .find(|(l, r, _)| ((if edge.to_right { *l } else { *r }) - edge.x).abs() <= px(4.))?;
    let sw = px(28.);
    for from_right in [!edge.to_right, edge.to_right] {
        let x = if from_right { right - sw + 1 } else { left };
        let Some(mut side) = Surface::sample(owner, x, 0, sw, h) else {
            continue;
        };
        let data = side.pixels();
        let at =
            |dx: i32, y: i32| data[(y * sw + if from_right { sw - 1 - dx } else { dx }) as usize];
        if distance(at(0, middle), stroke) > 5 {
            continue;
        }
        let mut first = middle;
        let mut last = middle;
        while first > 0 && distance(at(0, first - 1), stroke) <= 5 {
            first -= 1;
        }
        while last + 1 < h && distance(at(0, last + 1), stroke) <= 5 {
            last += 1;
        }
        let horizontal = |y: i32| (px(12.)..px(26.)).all(|dx| distance(at(dx, y), stroke) <= 6);
        if let (Some(top), Some(bottom)) = (
            ((first - px(12.)).max(0)..=first)
                .rev()
                .find(|&y| horizontal(y)),
            (last..=(last + px(12.)).min(h - 1)).find(|&y| horizontal(y)),
        ) {
            return Some(MenuBounds {
                left,
                top,
                right,
                bottom,
                stroke,
            });
        }
    }
    None
}

fn root_crossing_stroke(owner: HWND, root: MenuBounds, seam: i32, scale: f64) -> Option<u32> {
    let px = |n: f64| (n * scale).round() as i32;
    let d = px(2.).max(2);
    if seam < px(32.) {
        return None;
    }
    for from_right in [false, true] {
        let edge = if from_right { root.right } else { root.left };
        let start = edge - d;
        let w = d * 2 + 1;
        let Some(mut strip) = Surface::sample(owner, start, seam - px(30.), w, px(30.)) else {
            continue;
        };
        let data = strip.pixels();
        let mut run = 0;
        let mut stroke = root.stroke;
        for row in data.chunks_exact(w as usize) {
            let color = row[d as usize] & 0xffffff;
            if distance(row[0], color) > 5 && distance(row[(w - 1) as usize], color) > 5 {
                if run == 0 || distance(color, stroke) > 5 {
                    stroke = color;
                    run = 0;
                }
                run += 1;
                if run >= px(14.) {
                    return Some(stroke);
                }
            } else {
                run = 0;
            }
        }
    }
    None
}

fn root_bottom_visible(owner: HWND, root: MenuBounds, scale: f64) -> bool {
    let sw = (28. * scale).round() as i32;
    let y = root.bottom - sw + 1;
    [(root.left, false), (root.right - sw + 1, true)]
        .into_iter()
        .any(|(x, right)| {
            Surface::sample(owner, x, y, sw, sw).is_some_and(|mut corner| {
                corner_matches_side(corner.pixels(), sw, root.stroke, scale, right)
            })
        })
}

fn root_extends_below(owner: HWND, root: MenuBounds, height: i32, pad: i32) -> bool {
    // The menu can continue its opening animation after the first complete
    // corner was measured. Its straight side then crosses the small margin
    // beyond the old bottom. Grow the hole immediately so the new bottom
    // can be measured; do not leave the menu trapped inside the old bounds.
    let rows = pad.min(height - root.bottom - 1);
    rows > 0
        && [root.left, root.right].into_iter().any(|x| {
            Surface::sample(owner, x, root.bottom + 1, 1, rows).is_some_and(|mut edge| {
                edge.pixels()
                    .iter()
                    .all(|&pixel| distance(pixel, root.stroke) <= 5)
            })
        })
}
// Status popups grow upward. Winc puts the last stroke of a tooltip,
// a status menu and the Git picker on *different* rows (H-28, -27, -26).
// Only the shadow on the status bar is guaranteed to be visible at first.
#[derive(Clone, Copy, Debug)]
struct StatusEdge {
    left: i32,
    right: i32,
    row: i32,
    stroke: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StatusGap {
    left: i32,
    right: i32,
    top: i32,
    measuring: bool,
}

fn status_edge(data: &[u32], w: i32, scale: f64) -> Option<StatusEdge> {
    let px = |v: f64| (v * scale).round() as i32;
    let rows = data.len() as i32 / w;
    let at = |x: i32, y: i32| data[(y * w + x) as usize] & 0xffffff;
    let d = px(1.5).max(1);
    // Prefer the outer stroke to the fill of the rounded corners.
    for y in (0..(rows - d).min(px(5.) + 1)).rev() {
        let mut x = 0;
        while x < w - px(18.) {
            let start = x;
            let color = at(x, y);
            x += 1;
            while x < w && distance(color, at(x, y)) <= 2 {
                x += 1
            }
            if x - start < px(18.) || x - start > px(720.) || start < px(4.) || x > w - px(3.) {
                continue;
            }
            if distance(at((start - px(5.)).max(0), y), color) < 7
                || distance(at((x + px(5.)).min(w - 1), y), color) < 7
            {
                continue;
            }
            let below = y + d;
            if [start + px(5.), (start + x) / 2, x - px(5.)]
                .into_iter()
                .all(|k| {
                    distance(color, at(k, below)) >= 8
                        && (y < d || distance(color, at(k, y - d)) >= 5)
                })
            {
                return Some(StatusEdge {
                    left: start - px(10.),
                    right: x + px(10.),
                    row: y,
                    stroke: color,
                });
            }
        }
    }
    None
}
// The first rows of the status bar have no text or buttons. Winc paints a
// soft shadow under the card here even when a child obscures the outline.
// Require a darker plateau on two rows, with normal bar color outside it.
// This also prevents stale pixels in a clipped parent DC from holding a hole
// open after Escape, and never samples the editor to decide whether to open.
fn status_shadow(data: &[u32], width: i32, scale: f64) -> Option<[i32; 2]> {
    let px = |v: f64| (v * scale).round() as i32;
    let row = |y: i32| &data[(y * width) as usize..((y + 1) * width) as usize];
    let a = row(px(1.));
    let b = row(px(2.));
    let light = |c: u32| ((c & 255) + ((c >> 8) & 255) + ((c >> 16) & 255)) as i32;
    let base = |r: &[u32]| light(r[0]).max(light(r[r.len() - 1]));
    let (bg_a, bg_b) = (base(a), base(b));
    let mut x = 0;
    while x < width {
        let start = x;
        let color = a[x as usize];
        x += 1;
        while x < width && (a[x as usize] ^ color) & 0xffffff == 0 {
            x += 1;
        }
        if x - start < px(16.) || x - start > px(730.) || bg_a - light(color) < 6 {
            continue;
        }
        let mid = ((start + x) / 2) as usize;
        if bg_b - light(b[mid]) >= 5
            && distance(b[mid], color) < 10
            && [start + px(4.), x - px(4.)]
                .into_iter()
                .all(|k| distance(b[k as usize], b[mid]) <= 3)
        {
            return Some([start, x]);
        }
    }
    None
}

// Follow the uninterrupted border up from just above the bottom corner.
// Labels, selected rows, arrows and search matches are inside this border.
fn side_start(data: &[u32], width: i32, stroke: u32, scale: f64) -> Option<i32> {
    let px = |v: f64| (v * scale).round() as i32;
    let rows = data.len() as i32 / width;
    let anchor = rows - px(12.);
    if anchor < 0 {
        return None;
    }
    let mut best = None;
    for x in 0..width {
        let matches = |y| distance(data[(y * width + x) as usize], stroke) <= 6;
        if !matches(anchor) {
            continue;
        }
        let mut y = anchor;
        while y > 0 && matches(y - 1) {
            y -= 1;
        }
        if anchor - y >= px(4.) {
            best = Some(best.map_or(y, |prev: i32| prev.min(y)));
        }
    }
    best
}

impl StatusEdge {
    fn side(&self, owner: HWND, start: i32, scale: f64) -> Option<i32> {
        let px = |v: f64| (v * scale).round() as i32;
        let width = px(9.);
        for x in [self.right - px(7.), self.left - px(2.)] {
            if let Some(mut strip) = Surface::sample(owner, x, start, width, self.row - start)
                && let Some(y) = side_start(strip.pixels(), width, self.stroke, scale)
            {
                return Some(start + y);
            }
        }
        None
    }
}
impl Cutout {
    pub fn search_dialog_visible(&self) -> bool {
        self.search.is_some()
    }

    pub fn tab_header(&self) -> i32 {
        if self.search_dialog_visible()
            || self.status.is_some()
            || self.applied.is_none_or(|r| r[3] != r[4])
        {
            0
        } else {
            self.controls[1]
        }
    }

    fn follow_submenus(&mut self, owner: HWND, size: [i32; 2], seam: i32, scale: f64) {
        let px = |n: f64| (n * scale).round() as i32;
        let [w, h] = size;
        let mut children = Vec::new();
        let Some(mut parent) = self.root else {
            self.children.clear();
            return;
        };
        // Each deeper menu is attached to the preceding menu. Measure only
        // after its near stroke becomes visible inside that menu's hole.
        for depth in 0..6 {
            let Some(edge) = submenu_edge(owner, parent, size, seam, scale) else {
                break;
            };
            let old = self.children.get(depth).filter(|old| {
                old.edge.to_right == edge.to_right
                    && (old.edge.x - edge.x).abs() <= px(3.)
                    && (old.edge.first - edge.first).abs() <= px(8.)
            });
            let stable = old.filter(|old| {
                old.measured
                    && (old.edge.last - edge.last).abs() <= px(3.)
                    && (old.edge.first - edge.first).abs() <= px(3.)
            });
            let (bounds, measured) = if let Some(stable) = stable {
                (stable.bounds, true)
            } else if let Some(bounds) = measure_submenu(owner, edge, size, scale) {
                (bounds, true)
            } else if let Some(old) = old {
                (old.bounds, old.measured)
            } else {
                let (l, r) = if edge.to_right {
                    (edge.x, (edge.x + px(424.)).min(w - 1))
                } else {
                    ((edge.x - px(424.)).max(0), edge.x)
                };
                // If the visible stroke stops at the parent's lower clip,
                // its real bottom can be outside that clip. Reveal enough
                // to measure the new card once, then keep its actual bounds.
                let bottom = if edge.last >= parent.bottom - px(3.) {
                    h - 1
                } else {
                    (edge.last + px(10.)).min(h - 1)
                };
                (
                    MenuBounds {
                        left: l,
                        right: r,
                        top: (edge.first - px(10.)).max(0),
                        bottom,
                        stroke: parent.stroke,
                    },
                    false,
                )
            };
            children.push(Submenu {
                edge,
                bounds,
                measured,
            });
            if !measured {
                break;
            }
            parent = bounds;
        }
        self.children = children;
    }

    fn status_gap(
        &mut self,
        owner: HWND,
        [w, h]: [i32; 2],
        [left, top]: [i32; 2],
        scale: f64,
    ) -> Option<StatusGap> {
        let px = |v: f64| (v * scale).round() as i32;
        let bar = h - px(STATUS_HEIGHT as f64);
        let mut shadow = Surface::sample(owner, 0, bar, w, px(2.) + 1)?;
        let [a, b] = status_shadow(shadow.pixels(), w, scale)?;
        if b + px(12.) <= left {
            return None;
        }
        let inside = |p: &StatusGap| {
            (p.left + left - a).abs() < px(24.) && (p.right + left - b).abs() < px(24.)
        };
        let prior = self.status.filter(inside);
        // Reveal only the bottom of the candidate first. This lets Winc
        // repaint its curved corners before we measure the straight edges.
        let start_y = h - px(29.);
        let outline = prior.and_then(|_| {
            let mut band = Surface::sample(owner, 0, start_y, w, px(8.))?;
            status_edge(band.pixels(), w, scale)
                .filter(|e| (e.left - a).abs() < px(24.) && (e.right - b).abs() < px(24.))
        });
        let Some(mut edge) = outline else {
            return Some(StatusGap {
                left: a - left - px(14.),
                right: b - left + px(14.),
                top: (bar - top - px(28.)).max(0),
                measuring: false,
            });
        };
        edge.row += start_y;
        let mut gap = StatusGap {
            left: edge.left - left,
            right: edge.right - left,
            top: (edge.row - top - px(28.)).max(0),
            measuring: false,
        };
        // Once open, remeasure inside the existing hole. The Git search
        // field and folding branch groups can change its height at any time.
        let start = prior.filter(|p| !p.measuring).map_or(0, |p| p.top);
        if prior.is_some()
            && let Some(y) = edge.side(owner, top + start, scale)
            && (start == 0 || y - top - start > px(5.))
        {
            gap.top = (y - top - px(10.)).max(0);
            return Some(gap);
        }
        // Winc clips child windows out of its painting. Briefly expose
        // two narrow strips so Winc can paint its own sides for measurement.
        // Keep the previously visible area while a list expands.
        if let Some(old) = prior {
            gap.top = old.top;
        } else {
            self.measuring_since = None;
        }
        let since = self.measuring_since.get_or_insert_with(Instant::now);
        if since.elapsed() < Duration::from_millis(140) {
            gap.measuring = true;
        } else if edge.row >= h - px(27.) {
            // Prefer an accessible menu if a theme hides its side stroke.
            gap.top = 0;
        }
        Some(gap)
    }
    pub fn moving(&mut self) {
        self.moved = Some(Instant::now());
        self.search = None;
    }
    pub fn slide(&mut self, owner: isize, panel: HWND, inset: i32) {
        // Only the moving top edge is a valid clip during a slide. The
        // editor's menus and system buttons must not follow the header.
        self.moving();
        self.sync(owner, panel, Some(inset), [0; 2]);
    }
    pub fn sync(&mut self, owner: isize, panel: HWND, clip: Option<i32>, controls: [i32; 2]) {
        let inset = clip.unwrap_or(0);
        let Some([x, y, w, h]) = host::host_rect(owner) else {
            return;
        };
        let Some([left, top, pw, ph]) = host::rect(panel) else {
            return;
        };
        let changed =
            self.controls != controls || self.applied.is_none_or(|r| r[..3] != [pw, ph, inset]);
        let probing = self.children.iter().any(|menu| !menu.measured)
            || self.status.is_some_and(|gap| gap.measuring);
        if !changed
            && !probing
            && self
                .last
                .is_some_and(|t| t.elapsed() < Duration::from_millis(16))
        {
            return;
        }
        self.last = Some(Instant::now());
        let scale = crate::terminal::scale(owner);
        let pad = (2. * scale).round() as i32;
        let seam = top - y + inset;
        let mut rect = [pw, ph, inset, 0, 0, 0];
        if clip.is_some() && (crate::splitter::dragging() || (changed && self.applied.is_some())) {
            self.moved = Some(Instant::now());
        }
        // Coalesced mouse moves leave gaps between frames. Never open a
        // probe strip in a stationary frame in the middle of the same drag.
        let moving = clip.is_some()
            && self
                .moved
                .is_some_and(|t| t.elapsed() < Duration::from_millis(140));
        if !moving {
            self.search = search_dialog(owner as HWND, [w, h], seam, scale, self.search);
        }
        let search_gap = self.search.and_then(|m| {
            let l = x + m.left - left - pad;
            let r = x + m.right - left + pad + 1;
            let t = y + m.top - top - pad;
            let b = y + m.bottom - top + pad + 1;
            (r > 0 && l < pw && b > inset && t < ph).then_some([l, t, r, b])
        });
        if moving {
            self.root = None;
            self.children.clear();
        } else {
            let preferred = self.root.map(|menu| [menu.left, menu.right]);
            let candidate = crossing(owner as HWND, w, seam, scale, preferred);
            let stroke = self
                .root
                .and_then(|menu| root_crossing_stroke(owner as HWND, menu, seam, scale));
            if let Some(color) = stroke
                && let Some(menu) = self.root.as_mut()
            {
                // Winc fades the first menu in. The border color observed
                // during its first frame may differ from the final stroke.
                menu.stroke = color;
            }
            let attached = self.root.is_some_and(|menu| {
                root_bottom_visible(owner as HWND, menu, scale)
                    || submenu_edge(owner as HWND, menu, [w, h], seam, scale).is_some()
            });
            let alive = self.root.is_some_and(|menu| {
                candidate.is_some_and(|[l, r]| {
                    (l - menu.left).abs() <= pad * 2 && (r - menu.right).abs() <= pad * 2
                }) || stroke.is_some()
                    || attached
            });
            if !alive {
                self.root = None;
                self.children.clear();
            }
            let expected = if alive { preferred } else { candidate };
            // An attached submenu can cover one of the parent's lower
            // corners. Preserve the parent while its other corner or the
            // child's attached stroke is still visible. Otherwise the
            // child's top edge can be mistaken for a shorter parent.
            let stable = alive && attached;
            // A layered viewport does not obscure Winc's DC. Confirm both
            // sides and a lower corner before cutting anything out. Editor
            // gutters crossing the future divider are not a menu.
            let detected = if !stable && (expected.is_some() || clip.is_none()) {
                detect(owner as HWND, w, h, seam, scale, expected)
            } else {
                None
            };
            if !stable
                && let Some(menu) = self.root
                && detected.is_none_or(|found| found.bottom <= menu.bottom)
                && root_extends_below(owner as HWND, menu, h, pad)
            {
                self.root = None;
                self.children.clear();
            } else if let Some(menu) = detected {
                self.root = Some(menu);
            }
            if let Some(menu) = self.root {
                rect[3] = x + menu.left - left - pad;
                rect[4] = x + menu.right - left + pad + 1;
                rect[5] = y + menu.bottom - top + pad + 1;
                self.follow_submenus(owner as HWND, [w, h], seam, scale);
            }
        }
        let child_holes: Vec<_> = self
            .children
            .iter()
            .filter_map(|menu| {
                let m = menu.bounds;
                let l = (x + m.left - left - pad).clamp(0, pw);
                let r = (x + m.right - left + pad + 1).clamp(0, pw);
                let t = (y + m.top - top - pad).clamp(inset, ph.max(inset));
                let b = (y + m.bottom - top + pad + 1).clamp(inset, ph.max(inset));
                (l < r && t < b).then_some([l, t, r, b])
            })
            .collect();
        let status = if moving || clip.is_none() {
            None
        } else {
            self.status_gap(owner as HWND, [w, h], [left - x, top - y], scale)
        };
        if !status.is_some_and(|gap| gap.measuring) {
            self.measuring_since = None;
        }
        if self.applied == Some(rect)
            && self.status == status
            && self.applied_search == search_gap
            && self.controls == controls
            && self.applied_children == child_holes
        {
            return;
        }
        // The viewport itself clips its children. With no overlapping popup
        // there is no need to recreate a large window region on every drag.
        if inset == 0
            && rect[3] == rect[4]
            && child_holes.is_empty()
            && search_gap.is_none()
            && status.is_none()
            && controls[0] == 0
        {
            if self.status.is_some()
                || self.applied_search.is_some()
                || self.controls[0] != 0
                || !self.applied_children.is_empty()
                || self
                    .applied
                    .is_some_and(|last| last[3] != last[4] || last[2] != 0)
            {
                unsafe {
                    SetWindowRgn(panel, null_mut(), 1);
                    RedrawWindow(
                        panel,
                        null(),
                        null_mut(),
                        RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_NOERASE,
                    );
                }
            }
            self.applied = Some(rect);
            self.controls = controls;
            self.status = None;
            self.applied_search = None;
            self.applied_children.clear();
            return;
        }
        let [_, _, _, x1, x2, bottom] = rect;
        unsafe {
            // The renderer paints the antialiased outer corners.
            let window = CreateRectRgn(0, inset, pw, ph);
            if window.is_null() {
                return;
            }
            let subtract = |a, b, end| {
                let hole = CreateRectRgn(a, inset, b, end);
                if !hole.is_null() {
                    CombineRgn(window, window, hole, RGN_DIFF);
                    DeleteObject(hole);
                }
            };
            if let Some([a, b, end]) = system_buttons(pw, inset, controls) {
                subtract(a, b, end);
            }
            if x2 > x1 && bottom > inset {
                subtract(x1, x2, bottom)
            }
            for &[l, t, r, b] in &child_holes {
                let hole = CreateRectRgn(l, t, r, b);
                if !hole.is_null() {
                    CombineRgn(window, window, hole, RGN_DIFF);
                    DeleteObject(hole);
                }
            }
            if let Some([l, t, r, b]) = search_gap {
                let diameter = (24. * scale).round() as i32 + pad * 2;
                let hole = CreateRoundRectRgn(l, t, r + 1, b + 1, diameter, diameter);
                if !hole.is_null() {
                    CombineRgn(window, window, hole, RGN_DIFF);
                    DeleteObject(hole);
                }
            }
            if let Some(StatusGap {
                left: l,
                right: r,
                top: t,
                measuring,
            }) = status
            {
                if measuring {
                    let narrow = (7. * scale).round() as i32;
                    for (a, b) in [(l, l + narrow), (r - narrow, r)] {
                        let probe = CreateRectRgn(a, inset, b, ph);
                        if !probe.is_null() {
                            CombineRgn(window, window, probe, RGN_DIFF);
                            DeleteObject(probe);
                        }
                    }
                }
                let gap = CreateRoundRectRgn(
                    l,
                    t,
                    r,
                    ph + (10. * scale) as i32,
                    (10. * scale) as i32,
                    (10. * scale) as i32,
                );
                if !gap.is_null() {
                    CombineRgn(window, window, gap, RGN_DIFF);
                    DeleteObject(gap);
                }
            }
            // A moving top edge already has a synchronous Dock::present
            // pending. Menu-only changes still need their own repaint.
            let presenting = clip.is_some()
                && self.applied.is_some_and(|r| r[..2] == [pw, ph] && r[2] != inset);
            if SetWindowRgn(panel, window, i32::from(!presenting)) != 0 {
                if !presenting {
                    RedrawWindow(
                        panel,
                        null(),
                        null_mut(),
                        RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_NOERASE,
                    );
                }
                self.controls = controls;
                self.status = status;
                self.applied_search = search_gap;
                self.applied_children = child_holes;
                self.applied = Some(rect)
            } else {
                DeleteObject(window);
            }
        }
    }
    pub fn clear(&mut self, panel: HWND) {
        if self.applied.is_some() {
            unsafe {
                SetWindowRgn(panel, null_mut(), 1);
                RedrawWindow(
                    panel,
                    null(),
                    null_mut(),
                    RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_NOERASE,
                );
            }
        }
        self.applied = None;
        self.controls = [0; 2];
        self.moved = None;
        self.status = None;
        self.measuring_since = None;
        self.root = None;
        self.search = None;
        self.applied_search = None;
        self.children.clear();
        self.applied_children.clear();
        self.last = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_clipped_split_header_can_track_tabs_unless_a_menu_covers_it() {
        let mut cutout = Cutout {
            controls: [0, 36],
            applied: Some([1610, 1008, 665, 0, 0, 0]),
            ..Cutout::default()
        };
        assert_eq!(cutout.tab_header(), 36);
        cutout.applied = Some([1610, 1008, 665, 24, 264, 800]);
        assert_eq!(cutout.tab_header(), 0);
        cutout.applied = Some([1610, 1008, 725, 0, 0, 0]);
        cutout.controls = [0; 2];
        assert_eq!(cutout.tab_header(), 0);
    }
    #[test]
    fn file_search_survives_focus_change_and_clears_on_escape() {
        for scale in [0.7, 0.8, 1., 1.25, 1.5, 2., 3., 6.] {
            let px = |v: f64| (v * scale).round() as usize;
            for (bg, border, focused, filled) in [
                (0x1b1e24, 0x373a41, 0x78aef2, 0x26292f),
                (0xffffff, 0xebebeb, 0x2974c5, 0xf4f4f4),
            ] {
                let mut column = vec![bg; px(180.)];
                let top = px(69.);
                let upper = top + px(50.);
                let lower = top + px(79.);
                column[top] = border;
                assert!(search_tops(&column, scale).next().is_none());
                column[upper] = focused;
                column[lower] = focused;
                assert_eq!(search_tops(&column, scale).next(), Some(top as i32));
                column[upper..=lower].fill(filled);
                assert_eq!(search_tops(&column, scale).next(), Some(top as i32));
                column.fill(bg);
                assert!(search_tops(&column, scale).next().is_none());
                assert!(search_tops(&column[..px(70.)], scale).next().is_none());
            }
        }
    }

    #[test]
    fn file_search_tracks_moved_and_resized_cards_without_matching_menus_or_dividers() {
        let mut row = vec![0x1b1e24; 1280];
        for (l, r) in [(259, 1020), (322, 1083), (259, 1129)] {
            row.fill(0x1b1e24);
            row[l + 12..=r - 12].fill(0x373a41);
            assert_eq!(search_span(&row, 640, 1.), Some([l as i32, r as i32]));
        }
        row.fill(0x373a41);
        assert!(search_span(&row, 640, 1.).is_none());
        row[500..760].fill(0x26292f);
        assert!(search_span(&row, 640, 1.).is_none());
    }

    #[test]
    fn header_covers_all_terminal_buttons_but_keeps_windows_controls_accessible() {
        use crate::dock::Area;
        for percent in 70..=300 {
            let scale = f64::from(percent) / 100.;
            let px = |n: f64| (scale * n).round() as i32;
            let width = px(1024.) - px(6.) - 1;
            for area in [Area::Overlay, Area::Shared, Area::Terminal] {
                assert_eq!(system_buttons(width, 0, area.controls(scale)), None);
            }
            let [l, r, bottom] = system_buttons(width, 0, Area::Maximized.controls(scale)).unwrap();
            assert_eq!(r, width);
            assert_eq!(bottom, px(46.) - px(6.) - 1);
            for center in [126., 158., 190.] {
                assert!(px(1024.) - px(center - 14.) < l);
            }
            for center in [26., 56., 86.] {
                assert!(px(1024.) - px(center + 14.) >= l);
                assert!(px(1024.) - px(center - 14.) < r);
            }
        }
    }
    #[test]
    fn flush_bar_distinguishes_branch_picker_from_editor_and_menu_shadow() {
        for scale in [1., 1.25, 1.5, 2.] {
            let px = |v: f64| (v * scale).round() as usize;
            let w = px(1280.);
            for (bar, shadow, ink) in [
                (0x26282c, 0x1a1c1f, 0x3a3b3f),
                (0x15171c, 0x0f1013, 0x373a41),
            ] {
                let mut band = vec![bar; w * px(8.)];
                let y = px(29.) - px(26.);
                let start = px(235.);
                let end = px(505.);
                for row in band.chunks_mut(w).take(y) {
                    row[start..end].fill(ink);
                }
                assert!(status_shadow(&band[y * w..], w as i32, scale).is_none());
                for row in band.chunks_mut(w).skip(y + 1) {
                    row[start..end].fill(shadow);
                }
                band[..w * y].fill(0x1e1f22);
                band[y * w + start..y * w + end].fill(ink);
                assert_eq!(
                    status_shadow(&band[y * w..], w as i32, scale),
                    Some([start as i32, end as i32])
                );
                let edge = status_edge(&band, w as i32, scale).unwrap();
                assert_eq!(edge.row, y as i32);
                assert!(edge.left < start as i32 && edge.right > end as i32);
                for height in [26., 60., 240., 518.] {
                    let rows = px(height + 55.);
                    let top = px(63.);
                    let mut side = vec![0x18191a; rows * 9];
                    for row in side.chunks_mut(9).take(rows - px(8.)).skip(top) {
                        row[3] = ink;
                    }
                    assert_eq!(side_start(&side, 9, ink, scale), Some(top as i32));
                }
            }
        }
    }
    #[test]
    fn status_button_tips_leave_a_narrow_border_above_the_status_bar() {
        for scale in [1., 1.25, 1.5, 2.] {
            let px = |x: f64| (x * scale).round() as usize;
            let width = px(620.);
            let mut band = vec![0x1c1f24; width * px(8.)];
            assert!(status_edge(&band, width as i32, scale).is_none());
            let row = px(1.) * width;
            band[row + px(410.)..row + px(570.)].fill(0x383b42);
            let edge = status_edge(&band, width as i32, scale).unwrap();
            assert!(edge.left < px(405.) as i32 && edge.right > px(575.) as i32);
            band.fill(0x1c1f24);
            band[row + px(551.)..row + px(556.)].fill(0xffffff);
            assert!(status_edge(&band, width as i32, scale).is_none());
        }
    }
    #[test]
    fn overlapping_only_the_rounded_corner_still_probes_both_sides() {
        let mut band = vec![0x1e1f22; 320 * 32];
        for (y, row) in band.chunks_mut(320).enumerate() {
            row[20..=294].fill(0x23272e);
            let shift = y.saturating_sub(24);
            row[20 + shift] = 0x373a41;
            row[294 - shift] = 0x373a41;
        }
        assert_eq!(crossing_pixels(&band, 320, 32, 1., None), Some([20, 294]));
        band.fill(0x1e1f22);
        assert_eq!(crossing_pixels(&band, 320, 32, 1., None), None);
    }
    #[test]
    fn shortcut_stroke_cannot_shorten_the_menu_by_21_pixels() {
        let mut data = vec![0x1e1f22; 320 * 31];
        for (y, row) in data.chunks_mut(320).enumerate() {
            row[20..=244].fill(0x23272e);
            row[20] = 0x373a41;
            row[244] = 0x373a41;
            if (19..29).contains(&y) {
                row[223] = 0x373a41;
            }
        }
        assert_eq!(edges(&data, 320, 25, 1.), [(20, 244, 0x373a41)]);
        for scale in [0.75, 1., 1.25, 1.5, 2., 3., 4.] {
            let w = (28.0_f64 * scale).round() as usize;
            let mut corner = vec![0x23272e; w * w];
            corner[w * (w - 1)..].fill(0x373a41);
            assert!(!corner_matches(&corner, w as i32, 0x373a41, scale));
            for row in corner.chunks_mut(w) {
                row[w - 1] = 0x373a41;
            }
            assert!(corner_matches(&corner, w as i32, 0x373a41, scale));
        }
    }
    #[test]
    fn sides_are_paired_only_across_a_realistic_menu_width() {
        for scale in [1, 2, 3] {
            let w = 640 * scale;
            let mut pixels = vec![0x1e1f22; (w * 31 * scale) as usize];
            for row in pixels.chunks_mut(w as usize) {
                let l = 60 * scale as usize;
                let r = 285 * scale as usize;
                row[l..=r].fill(0x23272e);
                row[l] = 0x373a41;
                row[r] = 0x373a41;
            }
            let e = edges(&pixels, w, 15 * scale, scale as f64);
            assert_eq!(e, [(60 * scale, 285 * scale, 0x373a41)]);
            pixels.fill(0x23272e);
            assert!(edges(&pixels, w, 15 * scale, scale as f64).is_empty());
        }
    }
    #[test]
    fn crossing_keeps_the_existing_parent_when_another_menu_appears() {
        let (w, h) = (640, 32);
        let mut pixels = vec![0x1e1f22; w * h];
        for row in pixels.chunks_mut(w) {
            for (l, r) in [(30, 230), (245, 470)] {
                row[l..=r].fill(0x26282c);
                row[l] = 0x3a3b3f;
                row[r] = 0x3a3b3f;
            }
        }
        assert_eq!(
            crossing_pixels(&pixels, w as i32, h as i32, 1., Some([245, 470])),
            Some([245, 470])
        );
    }
}
