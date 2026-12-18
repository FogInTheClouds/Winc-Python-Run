//! Direct2D/DirectWrite drawing for the native child HWND.
use std::{cell::RefCell, collections::HashMap, sync::LazyLock};
use windows::{
    Win32::{
        Foundation::{E_FAIL, RECT},
        Graphics::{
            Direct2D::{Common::*, *},
            DirectWrite::*,
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Gdi::HDC,
        },
    },
    core::{Interface, w},
};
use windows_numerics::Vector2;

pub type Color = [u8; 3];
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}
impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self {
            x,
            y,
            w: w.max(0.),
            h: h.max(0.),
        }
    }
    pub fn right(self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(self) -> f32 {
        self.y + self.h
    }
    pub fn contains(self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
    pub fn inset(self, n: f32) -> Self {
        Self::new(self.x + n, self.y + n, self.w - 2. * n, self.h - 2. * n)
    }
    fn d2(self) -> D2D_RECT_F {
        D2D_RECT_F {
            left: self.x,
            top: self.y,
            right: self.right(),
            bottom: self.bottom(),
        }
    }
}
fn rgba([r, g, b]: Color) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: r as f32 / 255.,
        g: g as f32 / 255.,
        b: b as f32 / 255.,
        a: 1.,
    }
}
fn point(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}

#[derive(Clone)]
pub struct Colors {
    values: HashMap<String, Color>,
    pub radius: f32,
    pub zoom: f32,
}
impl Default for Colors {
    fn default() -> Self {
        Self::from_css(
            ":root{--bg:#1f2023;--frame:#26282c;--txt:#dfe1e5;--output:#bcbec4;--dim:#9297a1;--faint:#858992;--line:#28292d;--edge:#494b51;--popup:#292b2f;--popup-text:#dfe1e5;--popup-dim:#a5abb5;--popup-edge:#474a50;--hover:#37393e;--selected:#294573;--selected-text:#a5c7fc;--tab:#243454;--tab-text:#6c9fe8;--python:#6ca6e0;--menu-focus:#294578;--menu-text:#ffffff;--blue:#3574f0;--accent:#5989d9;--green:#69ad71;--danger:#da5157;--stderr:#e68287;--input:#79c58a;--link:#77a9f7;--caret:#d5d8df;--selection:#214283;--selection-text:#f1f4fe;--hit:#345b40;--hit-text:#dfe1e5;--hit-here:#214f9c;--hit-here-text:#f2f5ff;--thumb:#55575b;--thumb-hover:#6e7075;--current:#293345;}",
        )
    }
}
impl Colors {
    pub fn from_css(css: &str) -> Self {
        let mut values = HashMap::new();
        let (mut radius, mut zoom) = (10_f32, 1_f32);
        for item in css
            .trim_start_matches(":root{")
            .trim_end_matches('}')
            .split(';')
        {
            let Some((key, value)) = item.split_once(':') else {
                continue;
            };
            let Some(key) = key.strip_prefix("--") else {
                continue;
            };
            if key == "island-radius" {
                radius = value.trim_end_matches("px").parse().unwrap_or(10.);
            }
            if key == "winc-zoom" {
                zoom = value.parse().unwrap_or(1.);
            }
            if let Some(hex) = value.strip_prefix('#').filter(|x| x.len() == 6)
                && let Ok(n) = u32::from_str_radix(hex, 16)
            {
                let [_, r, g, b] = n.to_be_bytes();
                values.insert(key.into(), [r, g, b]);
            }
        }
        Self {
            values,
            radius,
            zoom: zoom.clamp(0.7, 2.),
        }
    }
    pub fn get(&self, name: &str) -> Color {
        self.values
            .get(name)
            .copied()
            .or_else(|| self.values.get("txt").copied())
            .unwrap_or([210, 214, 220])
    }
}

// Use the same Windows font order as Winc's CPUI renderer. Query DirectWrite
// once so canvas text, native edit controls and printing agree on the family.
static SYSTEM_MONO: LazyLock<Option<&'static str>> = LazyLock::new(|| unsafe {
    let write: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
    let mut fonts = None;
    write.GetSystemFontCollection(&mut fonts, false).ok()?;
    let fonts = fonts?;
    ["Cascadia Mono", "Consolas"].into_iter().find(|name| {
        let mut present = windows::core::BOOL::default();
        let mut index = 0;
        fonts
            .FindFamilyName(&windows::core::HSTRING::from(*name), &mut index, &mut present)
            .is_ok()
            && present.as_bool()
    })
});
pub fn mono_family() -> &'static str {
    SYSTEM_MONO.unwrap_or("Courier New")
}

pub struct Renderer {
    factory: ID2D1Factory,
    write: IDWriteFactory,
    target: Option<ID2D1DCRenderTarget>,
    frame: Option<crate::badge::Surface>,
    frame_size: [u32; 2],
    formats: RefCell<HashMap<(u32, bool), IDWriteTextFormat>>,
    font: Option<EmbeddedFont>,
}
struct EmbeddedFont {
    collection: IDWriteFontCollection,
    name: Vec<u16>,
    loader: IDWriteInMemoryFontFileLoader,
}
impl EmbeddedFont {
    fn load(write: &IDWriteFactory) -> Option<Self> {
        // DirectWrite can unpack the same OFL WOFF2 shipped by the original
        // console. This keeps the user's existing font without installing it.
        let bytes = include_bytes!("../web/JetBrainsMono-Regular.woff2");
        unsafe {
            let factory: IDWriteFactory5 = write.cast().ok()?;
            let stream = factory
                .UnpackFontFile(
                    DWRITE_CONTAINER_TYPE_WOFF2,
                    bytes.as_ptr().cast(),
                    bytes.len() as u32,
                )
                .ok()?;
            let len = stream.GetFileSize().ok()?;
            if len > 8 * 1024 * 1024 {
                return None;
            }
            let (mut ptr, mut context) = (std::ptr::null_mut(), std::ptr::null_mut());
            stream
                .ReadFileFragment(&mut ptr, 0, len, &mut context)
                .ok()?;
            let loader = factory.CreateInMemoryFontFileLoader().ok();
            let Some(loader) = loader else {
                stream.ReleaseFileFragment(context);
                return None;
            };
            if write.RegisterFontFileLoader(&loader).is_err() {
                stream.ReleaseFileFragment(context);
                return None;
            }
            let file = loader.CreateInMemoryFontFileReference(
                write,
                ptr,
                len as u32,
                None::<&windows::core::IUnknown>,
            );
            stream.ReleaseFileFragment(context);
            let result = (|| {
                let builder = factory.CreateFontSetBuilder().ok()?;
                builder.AddFontFile(&file.ok()?).ok()?;
                let set = builder.CreateFontSet().ok()?;
                let collection: IDWriteFontCollection = factory
                    .CreateFontCollectionFromFontSet(&set)
                    .ok()?
                    .cast()
                    .ok()?;
                let names = collection.GetFontFamily(0).ok()?.GetFamilyNames().ok()?;
                let mut name = vec![0; names.GetStringLength(0).ok()? as usize + 1];
                names.GetString(0, &mut name).ok()?;
                Some((collection, name))
            })();
            match result {
                Some((collection, name)) => Some(Self {
                    collection,
                    name,
                    loader,
                }),
                None => {
                    let _ = write.UnregisterFontFileLoader(&loader);
                    None
                }
            }
        }
    }
}
impl Renderer {
    pub fn new() -> windows::core::Result<Self> {
        unsafe {
            let write = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let font = if SYSTEM_MONO.is_none() {
                EmbeddedFont::load(&write)
            } else {
                None
            };
            Ok(Self {
                factory: D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?,
                write,
                target: None,
                frame: None,
                frame_size: [0; 2],
                formats: RefCell::new(HashMap::new()),
                font,
            })
        }
    }
    fn properties() -> D2D1_RENDER_TARGET_PROPERTIES {
        D2D1_RENDER_TARGET_PROPERTIES {
            // The destination is a CPU-accessible DIB. Avoid a synchronous
            // GPU readback of the entire surface on every divider move.
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_IGNORE,
            },
            dpiX: 96.,
            dpiY: 96.,
            ..Default::default()
        }
    }
    pub fn cached(&self, size: [u32; 2]) -> Option<&crate::badge::Surface> {
        self.frame
            .as_ref()
            .filter(|_| self.target.is_some() && self.frame_size == size)
    }
    pub fn draw(
        &mut self,
        dc: windows_sys::Win32::Graphics::Gdi::HDC,
        width: u32,
        height: u32,
        render: impl FnOnce(&Canvas),
    ) -> windows::core::Result<()> {
        if width == 0 || height == 0 {
            return Ok(());
        }
        if self.prepare(width, height, render)?.present(dc) {
            Ok(())
        } else {
            Err(windows::core::Error::new(
                E_FAIL,
                "Unable to present the console frame",
            ))
        }
    }
    pub fn prepare(
        &mut self,
        width: u32,
        height: u32,
        render: impl FnOnce(&Canvas),
    ) -> windows::core::Result<&crate::badge::Surface> {
        self.prepare_rows(width, height, height, render)
    }
    pub fn prepare_rows(
        &mut self,
        width: u32,
        height: u32,
        rows: u32,
        render: impl FnOnce(&Canvas),
    ) -> windows::core::Result<&crate::badge::Surface> {
        let rows = if self.cached([width, height]).is_some() {
            rows.min(height)
        } else {
            height
        };
        unsafe {
            if self.frame_size != [width, height] || self.frame.is_none() {
                // Release the previous target before its selected bitmap/DC.
                self.target = None;
                self.frame = crate::badge::Surface::new(width as i32, height as i32);
                self.frame_size = [width, height];
            }
            let frame = self.frame.as_ref().ok_or_else(|| {
                windows::core::Error::new(E_FAIL, "Unable to allocate the console frame")
            })?;
            if self.target.is_none() {
                self.target = Some(self.factory.CreateDCRenderTarget(&Self::properties())?);
            }
            // Paint into an unclipped memory DC. Binding a
            // D2D target to BeginPaint's changing clip during rapid moves can
            // retain fragments of the previous frame. The final BitBlt
            // respects the real window/child clip in one operation.
            self.target.as_ref().unwrap().BindDC(
                HDC(frame.dc()),
                &RECT {
                    left: 0,
                    top: 0,
                    right: width as i32,
                    bottom: rows as i32,
                },
            )?;
            let target: ID2D1RenderTarget = self.target.as_ref().unwrap().cast()?;
            target.BeginDraw();
            let canvas = Canvas {
                target: &target,
                renderer: self,
                brushes: RefCell::new(HashMap::new()),
            };
            render(&canvas);
            let result = target.EndDraw(None, None);
            if result.is_err() {
                self.target = None;
            }
            result?;
            Ok(frame)
        }
    }
    pub fn print(
        &self,
        dc: windows_sys::Win32::Graphics::Gdi::HDC,
        width: i32,
        height: i32,
        render: impl FnOnce(&Canvas),
    ) -> windows::core::Result<()> {
        unsafe {
            let target = self.factory.CreateDCRenderTarget(&Self::properties())?;
            target.BindDC(
                HDC(dc),
                &RECT {
                    left: 0,
                    top: 0,
                    right: width,
                    bottom: height,
                },
            )?;
            let target: ID2D1RenderTarget = target.cast()?;
            target.BeginDraw();
            render(&Canvas {
                target: &target,
                renderer: self,
                brushes: RefCell::new(HashMap::new()),
            });
            target.EndDraw(None, None)
        }
    }
    pub fn layout(
        &self,
        text: &str,
        size: f32,
        mono: bool,
        width: f32,
        height: f32,
    ) -> Option<IDWriteTextLayout> {
        let key = ((size * 64.).round() as u32, mono);
        let mut formats = self.formats.borrow_mut();
        unsafe {
            if !formats.contains_key(&key) {
                let family = windows::core::HSTRING::from(mono_family());
                let format = self
                    .write
                    .CreateTextFormat(
                        if mono {
                            let name = self.font.as_ref().map_or(family.as_ptr(), |f| f.name.as_ptr());
                            windows::core::PCWSTR(name)
                        } else {
                            w!("Segoe UI")
                        },
                        if mono {
                            self.font.as_ref().map(|f| &f.collection)
                        } else {
                            None
                        },
                        DWRITE_FONT_WEIGHT_NORMAL,
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        key.0 as f32 / 64.,
                        w!("zh-CN"),
                    )
                    .ok()?;
                let _ = format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                let _ = format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                if mono {
                    let _ = format.SetIncrementalTabStop(size * 0.6 * 4.);
                }
                formats.insert(key, format);
            }
            let utf16: Vec<u16> = text.encode_utf16().collect();
            self.write
                .CreateTextLayout(&utf16, &formats[&key], width.max(1.), height.max(1.))
                .ok()
        }
    }
}
impl Drop for Renderer {
    fn drop(&mut self) {
        self.formats.get_mut().clear();
        if let Some(font) = self.font.take() {
            let EmbeddedFont {
                collection,
                name: _,
                loader,
            } = font;
            drop(collection);
            unsafe {
                let _ = self.write.UnregisterFontFileLoader(&loader);
            }
        }
    }
}
pub fn text_width(layout: &IDWriteTextLayout) -> f32 {
    let mut m = DWRITE_TEXT_METRICS::default();
    unsafe {
        let _ = layout.GetMetrics(&mut m);
    }
    m.widthIncludingTrailingWhitespace
}
pub fn offset(text: &str, byte: usize) -> u32 {
    let mut byte = byte.min(text.len());
    while !text.is_char_boundary(byte) {
        byte -= 1;
    }
    text[..byte].encode_utf16().count() as u32
}
pub fn byte_at(text: &str, pos: u32) -> usize {
    let mut n = 0;
    for (i, c) in text.char_indices() {
        if n >= pos {
            return i;
        }
        n += c.len_utf16() as u32;
    }
    text.len()
}
pub fn hit(layout: &IDWriteTextLayout, text: &str, x: f32, y: f32) -> usize {
    let mut trailing = windows::core::BOOL(0);
    let mut inside = windows::core::BOOL(0);
    let mut m = DWRITE_HIT_TEST_METRICS::default();
    unsafe {
        let _ = layout.HitTestPoint(x, y, &mut trailing, &mut inside, &mut m);
    }
    byte_at(
        text,
        m.textPosition + if trailing.as_bool() { m.length } else { 0 },
    )
}
pub fn caret(layout: &IDWriteTextLayout, text: &str, byte: usize) -> f32 {
    if text.is_empty() {
        return 0.;
    }
    let (mut x, mut y) = (0., 0.);
    let mut m = DWRITE_HIT_TEST_METRICS::default();
    unsafe {
        if layout
            .HitTestTextPosition(offset(text, byte), false, &mut x, &mut y, &mut m)
            .is_err()
        {
            return text_width(layout);
        }
    }
    x
}

pub struct Canvas<'a> {
    target: &'a ID2D1RenderTarget,
    renderer: &'a Renderer,
    brushes: RefCell<HashMap<Color, ID2D1SolidColorBrush>>,
}
impl Canvas<'_> {
    fn brush(&self, c: Color) -> Option<ID2D1SolidColorBrush> {
        let mut b = self.brushes.borrow_mut();
        if let Some(v) = b.get(&c) {
            return Some(v.clone());
        }
        let v = unsafe { self.target.CreateSolidColorBrush(&rgba(c), None).ok()? };
        b.insert(c, v.clone());
        Some(v)
    }
    pub fn clear(&self, c: Color) {
        unsafe { self.target.Clear(Some(&rgba(c))) }
    }
    pub fn clip(&self, r: Rect) {
        unsafe {
            self.target
                .PushAxisAlignedClip(&r.d2(), D2D1_ANTIALIAS_MODE_ALIASED)
        }
    }
    pub fn unclip(&self) {
        unsafe { self.target.PopAxisAlignedClip() }
    }
    pub fn fill(&self, r: Rect, c: Color) {
        if let Some(b) = self.brush(c) {
            unsafe { self.target.FillRectangle(&r.d2(), &b) }
        }
    }
    pub fn round(&self, r: Rect, radius: f32, c: Color) {
        if let Some(b) = self.brush(c) {
            unsafe {
                self.target.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: r.d2(),
                        radiusX: radius,
                        radiusY: radius,
                    },
                    &b,
                )
            }
        }
    }
    pub fn edge(&self, r: Rect, radius: f32, c: Color) {
        if let Some(b) = self.brush(c) {
            unsafe {
                self.target.DrawRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: r.d2(),
                        radiusX: radius,
                        radiusY: radius,
                    },
                    &b,
                    1.,
                    None,
                )
            }
        }
    }
    pub fn line(&self, x: f32, y: f32, x2: f32, y2: f32, c: Color, stroke: f32) {
        if let Some(b) = self.brush(c) {
            unsafe {
                self.target
                    .DrawLine(point(x, y), point(x2, y2), &b, stroke, None)
            }
        }
    }
    pub fn circle(&self, x: f32, y: f32, r: f32, c: Color, filled: bool, stroke: f32) {
        if let Some(b) = self.brush(c) {
            let e = D2D1_ELLIPSE {
                point: point(x, y),
                radiusX: r,
                radiusY: r,
            };
            unsafe {
                if filled {
                    self.target.FillEllipse(&e, &b)
                } else {
                    self.target.DrawEllipse(&e, &b, stroke, None)
                }
            }
        }
    }
    pub fn layout(
        &self,
        s: &str,
        size: f32,
        mono: bool,
        w: f32,
        h: f32,
    ) -> Option<IDWriteTextLayout> {
        self.renderer.layout(s, size, mono, w, h)
    }
    pub fn text(&self, s: &str, r: Rect, size: f32, c: Color, mono: bool) {
        if let Some(layout) = self.layout(s, size, mono, r.w, r.h) {
            self.clip(r);
            self.draw_layout(&layout, r.x, r.y, c);
            self.unclip();
        }
    }
    pub fn draw_layout(&self, l: &IDWriteTextLayout, x: f32, y: f32, c: Color) {
        if let Some(b) = self.brush(c) {
            unsafe {
                self.target
                    .DrawTextLayout(point(x, y), l, &b, D2D1_DRAW_TEXT_OPTIONS_NONE)
            }
        }
    }
    pub fn ink(
        &self,
        l: &IDWriteTextLayout,
        text: &str,
        start: usize,
        end: usize,
        c: Color,
        underline: bool,
    ) {
        if start >= end {
            return;
        }
        if let Some(b) = self.brush(c) {
            let a = offset(text, start);
            let range = DWRITE_TEXT_RANGE {
                startPosition: a,
                length: offset(text, end) - a,
            };
            unsafe {
                let _ = l.SetDrawingEffect(&b, range);
                if underline {
                    let _ = l.SetUnderline(true, range);
                }
            }
        }
    }
    pub fn highlight(
        &self,
        l: &IDWriteTextLayout,
        text: &str,
        start: usize,
        end: usize,
        x: f32,
        y: f32,
        h: f32,
        c: Color,
    ) {
        if start >= end {
            return;
        }
        let a = caret(l, text, start);
        let b = caret(l, text, end);
        self.fill(Rect::new(x + a.min(b), y, (a - b).abs().max(1.), h), c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_hit_testing_uses_the_same_family_and_advance_as_layout() {
        let renderer = Renderer::new().unwrap();
        let text = "mWi1.py";
        for size in [12., 15., 18.] {
            let layout = renderer.layout(text, size, true, 300., 30.).unwrap();
            let mut family = [0; 64];
            unsafe { layout.GetFontFamilyName(0, &mut family, None).unwrap() };
            let len = family.iter().position(|&c| c == 0).unwrap();
            if renderer.font.is_none() {
                assert_eq!(String::from_utf16_lossy(&family[..len]), mono_family());
            }
            let cell = text_width(&layout) / text.len() as f32;
            for index in 0..text.len() {
                let x = caret(&layout, text, index);
                assert!((x - cell * index as f32).abs() < 0.1);
                assert_eq!(hit(&layout, text, x + cell * 0.25, 15.), index);
            }
        }
    }
}
