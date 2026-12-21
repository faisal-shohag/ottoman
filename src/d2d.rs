//! Direct2D + DirectWrite drawing for Ottoman's click-through layered windows (the pointer and the annotation
//! overlay). A [`Surface`] is a 32-bit premultiplied DIB in a memory DC with a Direct2D DC render target bound
//! to it; drawing happens in screen pixels (96 DPI target, callers scale by [`scale`]) and the DIB is pushed to
//! the window with `UpdateLayeredWindow`, so per-pixel alpha, click-through and capture flags stay plain Win32.
//! Text is DirectWrite in Inter (the embedded variable font, loaded into a private DirectWrite collection; Segoe
//! UI Variable if that fails), with tabular digits so counters do not jitter, antialiased in grayscale so it composites cleanly over whatever is under the window.

use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, POINT, RECT, SIZE},
        Graphics::{
            Direct2D::{
                Common::{D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_END_CLOSED, D2D1_PIXEL_FORMAT},
                D2D1_CAP_STYLE_ROUND, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT,
                D2D1_LINE_JOIN_ROUND, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
                D2D1_STROKE_STYLE_PROPERTIES, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory, ID2D1PathGeometry,
                ID2D1RenderTarget, ID2D1SolidColorBrush, ID2D1StrokeStyle,
            },
            DirectWrite::{
                DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_AXIS_TAG_OPTICAL_SIZE, DWRITE_FONT_AXIS_TAG_WEIGHT, DWRITE_FONT_AXIS_VALUE, DWRITE_FONT_FEATURE,
                DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_HIT_TEST_METRICS,
                DWRITE_TEXT_METRICS, DWRITE_TEXT_RANGE, DWRITE_WORD_WRAPPING_WRAP, DWriteCreateFactory, IDWriteFactory, IDWriteFactory5, IDWriteFontCollection,
                IDWriteTextFormat3, IDWriteTextLayout,
            },
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Gdi::{
                AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, BitBlt, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC,
                DeleteObject, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject,
            },
        },
        UI::{
            HiDpi::{GetDpiForMonitor, GetDpiForSystem, GetDpiForWindow, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow},
        },
    },
    core::{Interface, w},
};
use windows_numerics::{Matrix3x2, Vector2};

pub use windows::Win32::Graphics::DirectWrite::{DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_FONT_WEIGHT_REGULAR, DWRITE_FONT_WEIGHT_SEMI_BOLD};

/// Screen pixels per 96-DPI pixel on the primary display. The process is per-monitor DPI aware V2
/// (set in `main`), so every window and anchor shares physical pixels; prefer [`scale_for`] /
/// [`scale_at`] when the window or point is known, so secondary monitors scale correctly too.
pub fn scale() -> f32 {
    // SAFETY: plain metric query.
    unsafe { GetDpiForSystem() }.max(96) as f32 / 96.0
}

/// Display scale of the monitor `hwnd` sits on.
pub fn scale_for(hwnd: HWND) -> f32 {
    // SAFETY: metric query on our own window.
    unsafe { GetDpiForWindow(hwnd) }.max(96) as f32 / 96.0
}

/// Display scale of the monitor containing physical point `(x, y)`.
pub fn scale_at(x: i32, y: i32) -> f32 {
    // SAFETY: metric queries; nearest monitor when the point is off-screen.
    unsafe {
        let monitor = windows::Win32::Graphics::Gdi::MonitorFromPoint(POINT { x, y }, windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST);
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        dx.max(96) as f32 / 96.0
    }
}

/// Pure scale conversion, unit-tested: 96-DPI units to physical pixels.
pub fn scaled(v: f32, k: f32) -> f32 {
    v * k.max(0.5)
}

/// 0xRRGGBB at `alpha` as a Direct2D colour.
fn color(hex: u32, alpha: f32) -> D2D1_COLOR_F {
    let [r, g, b] = crate::theme::rgb(hex);
    D2D1_COLOR_F { r, g, b, a: alpha.clamp(0.0, 1.0) }
}

fn v(p: (f32, f32)) -> Vector2 {
    Vector2::new(p.0, p.1)
}

/// The embedded Inter variable font (weight and optical-size axes) as a private DirectWrite font collection
/// (Windows 10 1703+). The static files in `fonts::FILES` stay for the GDI edit controls.
fn inter(dw: &IDWriteFactory) -> windows::core::Result<IDWriteFontCollection> {
    // SAFETY: DirectWrite calls on our own objects; the font bytes are 'static, so no owner object is needed.
    unsafe {
        let f5: IDWriteFactory5 = dw.cast()?;
        let loader = f5.CreateInMemoryFontFileLoader()?;
        f5.RegisterFontFileLoader(&loader)?;
        let builder = f5.CreateFontSetBuilder()?;
        let data = include_bytes!("../assets/fonts/Inter-Variable.ttf");
        let file = loader.CreateInMemoryFontFileReference(&f5, data.as_ptr().cast(), data.len() as u32, None)?;
        builder.AddFontFile(&file)?;
        f5.CreateFontCollectionFromFontSet(&builder.CreateFontSet()?)?.cast()
    }
}

thread_local! {
    /// The DirectWrite factory and, when it loaded, the Inter collection.
    static DWRITE: Option<(IDWriteFactory, Option<IDWriteFontCollection>)> = {
        // SAFETY: plain factory creation.
        let dw = unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED) }.map_err(|e| tracing::warn!("DirectWrite is unavailable: {e}")).ok();
        dw.map(|dw| {
            let fonts = inter(&dw).map_err(|e| tracing::warn!("Inter is unavailable to DirectWrite, using Segoe UI Variable: {e}")).ok();
            (dw, fonts)
        })
    };
}

/// Laid-out text: its size in pixels and the layout to draw.
#[derive(Clone)]
pub struct Text {
    layout: IDWriteTextLayout,
    pub w: f32,
    pub h: f32,
    len: u32,
}

type LayoutCache = std::collections::HashMap<(u8, String, u32, i32, u32), Text>;

thread_local! {
    /// Laid-out text by (kind, text, size, weight, width): the pill and bubbles re-measure the same
    /// strings every frame, and DirectWrite layout is the expensive part. Bounded; cleared when full.
    static LAYOUTS: std::cell::RefCell<LayoutCache> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

fn cached(kind: u8, text: &str, px: f32, weight: DWRITE_FONT_WEIGHT, max_w: f32, make: impl FnOnce() -> Option<Text>) -> Option<Text> {
    let key = (kind, text.to_string(), px.to_bits(), weight.0, max_w.to_bits());
    if let Some(t) = LAYOUTS.with(|c| c.borrow().get(&key).cloned()) {
        return Some(t);
    }
    let made = make()?;
    LAYOUTS.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= 256 {
            c.clear();
        }
        c.insert(key, made.clone());
    });
    Some(made)
}

/// Lays `text` out in Inter (or Segoe UI Variable) at `px` pixels and `weight`, wrapping at `max_w`. None if DirectWrite fails.
pub fn text(text: &str, px: f32, weight: DWRITE_FONT_WEIGHT, max_w: f32) -> Option<Text> {
    cached(0, text, px, weight, max_w, || {
        DWRITE.with(|dw| {
            let (dw, fonts) = dw.as_ref()?;
            let family = if fonts.is_some() { w!("Inter") } else { w!("Segoe UI Variable Text") };
            layout(dw, text, family, fonts.as_ref(), px, weight, max_w, false, TEXT_OPSZ)
        })
    })
}

/// Like [`text`] in Inter Display (the optical size drawn for big type: tighter spacing, finer details). For
/// headings of 20 px and up.
pub fn display(text: &str, px: f32, weight: DWRITE_FONT_WEIGHT, max_w: f32) -> Option<Text> {
    DWRITE.with(|dw| {
        let (dw, fonts) = dw.as_ref()?;
        let family = if fonts.is_some() { w!("Inter") } else { w!("Segoe UI Variable Display") };
        layout(dw, text, family, fonts.as_ref(), px, weight, max_w, false, DISPLAY_OPSZ)
    })
}

/// Inter's optical sizes: text and display ends of its `opsz` axis.
const TEXT_OPSZ: f32 = 14.0;
const DISPLAY_OPSZ: f32 = 32.0;

/// Like [`text`] but on one line, cut with "…" when wider than `max_w`.
pub fn line(text: &str, px: f32, weight: DWRITE_FONT_WEIGHT, max_w: f32) -> Option<Text> {
    DWRITE.with(|dw| {
        let (dw, fonts) = dw.as_ref()?;
        let family = if fonts.is_some() { w!("Inter") } else { w!("Segoe UI Variable Text") };
        layout(dw, text, family, fonts.as_ref(), px, weight, max_w, true, TEXT_OPSZ)
    })
}

/// One glyph from the system icon font (Segoe Fluent Icons on Windows 11, Segoe MDL2 Assets on Windows 10).
pub fn icon(glyph: char, px: f32) -> Option<Text> {
    DWRITE.with(|dw| {
        let (dw, _) = dw.as_ref()?;
        let mut system = None;
        // SAFETY: DirectWrite queries on our own factory.
        let fluent = unsafe {
            dw.GetSystemFontCollection(&mut system, false).ok()?;
            let (mut index, mut exists) = (0, windows::core::BOOL::default());
            system?.FindFamilyName(w!("Segoe Fluent Icons"), &mut index, &mut exists).ok()?;
            exists.as_bool()
        };
        let family = if fluent { w!("Segoe Fluent Icons") } else { w!("Segoe MDL2 Assets") };
        layout(dw, &glyph.to_string(), family, None, px, DWRITE_FONT_WEIGHT_REGULAR, px * 2.0, true, TEXT_OPSZ)
    })
}

#[allow(clippy::too_many_arguments)]
fn layout(
    dw: &IDWriteFactory,
    text: &str,
    family: windows::core::PCWSTR,
    fonts: Option<&IDWriteFontCollection>,
    px: f32,
    weight: DWRITE_FONT_WEIGHT,
    max_w: f32,
    one_line: bool,
    opsz: f32,
) -> Option<Text> {
    {
        let wide: Vec<u16> = text.encode_utf16().collect();
        // SAFETY: DirectWrite calls on our own factory and layout.
        unsafe {
            let format = dw.CreateTextFormat(family, fonts, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, px, w!("en-us")).ok()?;
            if one_line {
                use windows::Win32::Graphics::DirectWrite::{DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP};
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP).ok()?;
                let sign = dw.CreateEllipsisTrimmingSign(&format).ok()?;
                format.SetTrimming(&DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() }, &sign).ok()?;
            } else {
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP).ok()?;
            }
            if fonts.is_some()
                && let Ok(f3) = format.cast::<IDWriteTextFormat3>()
            {
                // Pin both axes: the weight asked for, at the text or display optical size (Windows 10 1809+).
                let axes = [
                    DWRITE_FONT_AXIS_VALUE { axisTag: DWRITE_FONT_AXIS_TAG_WEIGHT, value: weight.0 as f32 },
                    DWRITE_FONT_AXIS_VALUE { axisTag: DWRITE_FONT_AXIS_TAG_OPTICAL_SIZE, value: opsz },
                ];
                let _ = f3.SetFontAxisValues(&axes);
            }
            let layout = dw.CreateTextLayout(&wide, &format, max_w.max(1.0), 10_000.0).ok()?;
            // Tabular digits: every figure is one width, so countdowns and counters hold still.
            if let Ok(typo) = dw.CreateTypography() {
                let _ = typo.AddFontFeature(DWRITE_FONT_FEATURE { nameTag: DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES, parameter: 1 });
                let _ = layout.SetTypography(&typo, DWRITE_TEXT_RANGE { startPosition: 0, length: wide.len() as u32 });
            }
            let mut m = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut m).ok()?;
            Some(Text { layout, w: m.widthIncludingTrailingWhitespace.min(max_w).ceil(), h: m.height.ceil(), len: wide.len() as u32 })
        }
    }
}

/// A decoded picture, premultiplied BGRA, ready to draw with [`Canvas::image`].
pub struct Image {
    bgra: Vec<u8>,
    pub w: u32,
    pub h: u32,
}

impl Image {
    pub fn from_png(bytes: &[u8]) -> Option<Image> {
        let img = image::load_from_memory(bytes).ok()?.to_rgba8();
        let (w, h) = img.dimensions();
        let bgra = img
            .pixels()
            .flat_map(|p| {
                let a = p[3] as u32;
                let m = |c: u8| (c as u32 * a / 255) as u8;
                [m(p[2]), m(p[1]), m(p[0]), p[3]]
            })
            .collect();
        Some(Image { bgra, w, h })
    }
}

impl Text {
    /// UTF-16 length, for revealing the text a character at a time.
    pub fn units(&self) -> u32 {
        self.len
    }

    /// Where the caret sits after the first `n` UTF-16 units, relative to the layout's origin: (x, line centre y).
    pub fn caret(&self, n: u32) -> (f32, f32) {
        let (mut x, mut y, mut m) = (0.0, 0.0, DWRITE_HIT_TEST_METRICS::default());
        // SAFETY: hit test on our own layout.
        let _ = unsafe { self.layout.HitTestTextPosition(n.saturating_sub(1), n > 0, &mut x, &mut y, &mut m) };
        (x, y + m.height / 2.0)
    }
}

/// A DIB-backed Direct2D target for one layered window, a window's paint, or a test. Frees its DC and DIB on drop.
pub struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    pub w: i32,
    pub h: i32,
    rt: ID2D1DCRenderTarget,
    round: ID2D1StrokeStyle,
}

impl Surface {
    pub fn new(w: i32, h: i32) -> Result<Surface, String> {
        let (w, h) = (w.max(1), h.max(1));
        // SAFETY: GDI and Direct2D creation; the DC and DIB live as long as the process's overlay threads.
        unsafe {
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen));
            ReleaseDC(None, screen);
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0).map_err(|e| e.to_string())?;
            let old = SelectObject(dc, bitmap.into());
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).map_err(|e| e.to_string())?;
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            let rt = factory.CreateDCRenderTarget(&props).map_err(|e| e.to_string())?;
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let round = factory
                .CreateStrokeStyle(
                    &D2D1_STROKE_STYLE_PROPERTIES {
                        startCap: D2D1_CAP_STYLE_ROUND,
                        endCap: D2D1_CAP_STYLE_ROUND,
                        lineJoin: D2D1_LINE_JOIN_ROUND,
                        ..Default::default()
                    },
                    None,
                )
                .map_err(|e| e.to_string())?;
            Ok(Surface { dc, bitmap, old, bits: bits as *mut u8, w, h, rt, round })
        }
    }

    /// Clears the region (left, top, right, bottom) to transparent and draws into it with screen coordinates.
    pub fn draw(&self, region: (i32, i32, i32, i32), f: impl FnOnce(&Canvas)) {
        let r = RECT { left: region.0.clamp(0, self.w), top: region.1.clamp(0, self.h), right: region.2.clamp(0, self.w), bottom: region.3.clamp(0, self.h) };
        if r.right <= r.left || r.bottom <= r.top {
            return;
        }
        // SAFETY: our own render target bound to our own DC.
        unsafe {
            if let Err(e) = self.rt.BindDC(self.dc, &r) {
                tracing::debug!("overlay BindDC failed: {e}");
                return;
            }
            self.rt.BeginDraw();
            self.rt.SetTransform(&Matrix3x2::translation(-r.left as f32, -r.top as f32));
            self.rt.Clear(Some(&D2D1_COLOR_F::default()));
            f(&Canvas { rt: &self.rt, round: &self.round });
            if let Err(e) = self.rt.EndDraw(None, None) {
                tracing::debug!("overlay EndDraw failed: {e}");
            }
        }
    }

    /// Shows the surface in `hwnd` at screen point `at` with per-pixel alpha.
    pub fn present(&self, hwnd: HWND, at: (i32, i32)) {
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8, ..Default::default() };
        // SAFETY: our own layered window and DC.
        unsafe {
            let _ = UpdateLayeredWindow(
                hwnd,
                None,
                Some(&POINT { x: at.0, y: at.1 }),
                Some(&SIZE { cx: self.w, cy: self.h }),
                Some(self.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }

    /// Copies the surface onto `dc` at `at`, opaque (for a normal window's paint; draw an opaque background first).
    pub fn blit(&self, dc: HDC, at: (i32, i32)) {
        // SAFETY: copies from our own DC into the caller's.
        unsafe {
            let _ = BitBlt(dc, at.0, at.1, self.w, self.h, Some(self.dc), 0, 0, SRCCOPY);
        }
    }

    /// The premultiplied BGRA pixels (for tests and previews).
    pub fn pixels(&self) -> &[u8] {
        // SAFETY: our own DIB of w*h 32-bit pixels; GDI is flushed by EndDraw.
        unsafe { std::slice::from_raw_parts(self.bits, (self.w * self.h * 4) as usize) }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: restores and frees the DC and DIB this surface created.
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Drawing calls for one frame. Colours are 0xRRGGBB plus an opacity.
pub struct Canvas<'a> {
    rt: &'a ID2D1DCRenderTarget,
    round: &'a ID2D1StrokeStyle,
}

impl Canvas<'_> {
    fn brush(&self, hex: u32, alpha: f32) -> Option<ID2D1SolidColorBrush> {
        // SAFETY: brush creation on our render target.
        unsafe { self.rt.CreateSolidColorBrush(&color(hex, alpha), None) }.ok()
    }

    fn target(&self) -> &ID2D1RenderTarget {
        self.rt
    }

    pub fn fill_circle(&self, c: (f32, f32), r: f32, hex: u32, alpha: f32) {
        self.fill_ellipse(c, (r, r), hex, alpha);
    }

    pub fn fill_ellipse(&self, c: (f32, f32), r: (f32, f32), hex: u32, alpha: f32) {
        if let Some(b) = self.brush(hex, alpha) {
            // SAFETY: drawing on our render target between BeginDraw/EndDraw.
            unsafe { self.target().FillEllipse(&D2D1_ELLIPSE { point: v(c), radiusX: r.0, radiusY: r.1 }, &b) };
        }
    }

    pub fn stroke_ellipse(&self, c: (f32, f32), r: (f32, f32), width: f32, hex: u32, alpha: f32) {
        if let Some(b) = self.brush(hex, alpha) {
            // SAFETY: as above.
            unsafe { self.target().DrawEllipse(&D2D1_ELLIPSE { point: v(c), radiusX: r.0, radiusY: r.1 }, &b, width, self.round) };
        }
    }

    fn rounded(rect: (f32, f32, f32, f32), radius: f32) -> D2D1_ROUNDED_RECT {
        D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: rect.0, top: rect.1, right: rect.0 + rect.2, bottom: rect.1 + rect.3 }, radiusX: radius, radiusY: radius }
    }

    /// Fills a rounded rectangle (left, top, width, height).
    pub fn fill_round_rect(&self, rect: (f32, f32, f32, f32), radius: f32, hex: u32, alpha: f32) {
        if let Some(b) = self.brush(hex, alpha) {
            // SAFETY: as above.
            unsafe { self.target().FillRoundedRectangle(&Self::rounded(rect, radius), &b) };
        }
    }

    pub fn stroke_round_rect(&self, rect: (f32, f32, f32, f32), radius: f32, width: f32, hex: u32, alpha: f32) {
        if let Some(b) = self.brush(hex, alpha) {
            // SAFETY: as above.
            unsafe { self.target().DrawRoundedRectangle(&Self::rounded(rect, radius), &b, width, self.round) };
        }
    }

    /// A closed polygon as a Direct2D path geometry.
    fn polygon(&self, pts: &[(f32, f32)]) -> Option<ID2D1PathGeometry> {
        let (first, rest) = pts.split_first()?;
        // SAFETY: a geometry from our render target's own factory, closed before it is drawn.
        unsafe {
            let g = self.rt.GetFactory().ok()?.CreatePathGeometry().ok()?;
            let sink = g.Open().ok()?;
            sink.BeginFigure(v(*first), D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLines(&rest.iter().map(|p| v(*p)).collect::<Vec<_>>());
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close().ok()?;
            Some(g)
        }
    }

    pub fn fill_polygon(&self, pts: &[(f32, f32)], hex: u32, alpha: f32) {
        if let (Some(g), Some(b)) = (self.polygon(pts), self.brush(hex, alpha)) {
            // SAFETY: as above.
            unsafe { self.target().FillGeometry(&g, &b, None) };
        }
    }

    /// Strokes a polygon's outline with round joins (so a wide stroke also rounds its corners).
    pub fn stroke_polygon(&self, pts: &[(f32, f32)], width: f32, hex: u32, alpha: f32) {
        if let (Some(g), Some(b)) = (self.polygon(pts), self.brush(hex, alpha)) {
            // SAFETY: as above.
            unsafe { self.target().DrawGeometry(&g, &b, width, self.round) };
        }
    }

    /// A line with round caps.
    pub fn line(&self, a: (f32, f32), b: (f32, f32), width: f32, hex: u32, alpha: f32) {
        if let Some(br) = self.brush(hex, alpha) {
            // SAFETY: as above.
            unsafe { self.target().DrawLine(v(a), v(b), &br, width, self.round) };
        }
    }

    /// Draws `img` scaled into `rect` (left, top, width, height).
    pub fn image(&self, img: &Image, rect: (f32, f32, f32, f32)) {
        let props = windows::Win32::Graphics::Direct2D::D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        // SAFETY: the bitmap copies our pixels; drawing between BeginDraw/EndDraw.
        unsafe {
            let Ok(bitmap) = self.target().CreateBitmap(
                windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_U { width: img.w, height: img.h },
                Some(img.bgra.as_ptr().cast()),
                img.w * 4,
                &props,
            ) else {
                return;
            };
            let dest = D2D_RECT_F { left: rect.0, top: rect.1, right: rect.0 + rect.2, bottom: rect.1 + rect.3 };
            self.target().DrawBitmap(&bitmap, Some(&dest), 1.0, windows::Win32::Graphics::Direct2D::D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
        }
    }

    /// Draws `t` at `origin`, showing only its first `shown` UTF-16 units (the rest stays laid out but invisible,
    /// so streamed text never reflows).
    pub fn text(&self, t: &Text, origin: (f32, f32), shown: u32, hex: u32, alpha: f32) {
        let (Some(b), Some(clear)) = (self.brush(hex, alpha), self.brush(hex, 0.0)) else { return };
        // SAFETY: as above; the drawing effect is a brush, which Direct2D's text renderer understands.
        unsafe {
            // Layouts are cached and shared across frames, so the visible part is reset too: otherwise characters
            // hidden in an earlier frame stay transparent once they should show.
            let visible = DWRITE_TEXT_RANGE { startPosition: 0, length: shown.min(t.len) };
            let hidden = DWRITE_TEXT_RANGE { startPosition: shown.min(t.len), length: t.len.saturating_sub(shown) };
            let _ = t.layout.SetDrawingEffect(&b, visible);
            let _ = t.layout.SetDrawingEffect(&clear, hidden);
            self.target().DrawTextLayout(v(origin), &t.layout, &b, D2D1_DRAW_TEXT_OPTIONS_NONE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_premultiplied_shapes_and_text() {
        let s = Surface::new(120, 60).unwrap();
        let t = text("Hello", 20.0, DWRITE_FONT_WEIGHT_REGULAR, 200.0).expect("DirectWrite");
        assert!(t.w > 20.0 && t.h > 15.0, "{}x{}", t.w, t.h);
        assert!(t.caret(5).0 > t.caret(1).0, "caret moves along the text");
        s.draw((0, 0, 120, 60), |c| {
            c.fill_circle((20.0, 30.0), 10.0, 0x000000, 1.0);
            c.text(&t, (40.0, 10.0), 5, 0xFFFFFF, 1.0);
        });
        let px = s.pixels();
        let at = |x: usize, y: usize| &px[(y * 120 + x) * 4..(y * 120 + x) * 4 + 4];
        assert_eq!(at(20, 30)[3], 255, "opaque circle");
        assert_eq!(at(2, 2)[3], 0, "clear corner");
        assert!(px.chunks(4).skip(40).any(|p| p[3] > 200 && p[0] > 200), "white text drawn");
        assert!(px.chunks(4).all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]), "premultiplied");
    }

    #[test]
    fn a_cached_layout_reveals_text_hidden_in_an_earlier_frame() {
        let s = Surface::new(200, 40).unwrap();
        let t = text("Hello there", 20.0, DWRITE_FONT_WEIGHT_REGULAR, 400.0).expect("DirectWrite");
        let inked = |shown: u32| {
            s.draw((0, 0, 200, 40), |c| c.text(&t, (0.0, 5.0), shown, 0xFFFFFF, 1.0));
            s.pixels().chunks(4).filter(|p| p[3] > 128).count()
        };
        let part = inked(2);
        assert!(inked(11) > part * 2, "the rest shows after a frame that hid it");
    }

    #[test]
    fn digits_are_tabular_and_headings_use_the_display_size() {
        let w = |s: &str| text(s, 20.0, DWRITE_FONT_WEIGHT_REGULAR, 1000.0).unwrap().w;
        assert_eq!(w("1111"), w("0000"), "every digit the same width");
        let title = "Control safety settings";
        let (t, d) = (w(title), display(title, 20.0, DWRITE_FONT_WEIGHT_REGULAR, 1000.0).unwrap().w);
        assert!(d < t - 1.0, "Inter Display sets tighter than text ({d} vs {t})");
    }

    #[test]
    fn uses_the_embedded_inter() {
        DWRITE.with(|dw| {
            let (_, fonts) = dw.as_ref().unwrap();
            let fonts = fonts.as_ref().expect("Inter loads into DirectWrite");
            let (mut index, mut found) = (0u32, windows::core::BOOL::default());
            // SAFETY: lookup on our own collection.
            unsafe { fonts.FindFamilyName(w!("Inter"), &mut index, &mut found) }.unwrap();
            assert!(found.as_bool(), "Inter family present");
        });
    }

    #[test]
    fn hidden_text_draws_nothing() {
        let s = Surface::new(120, 40).unwrap();
        let t = text("Hidden", 20.0, DWRITE_FONT_WEIGHT_REGULAR, 200.0).unwrap();
        s.draw((0, 0, 120, 40), |c| c.text(&t, (4.0, 4.0), 0, 0xFFFFFF, 1.0));
        assert!(s.pixels().chunks(4).all(|p| p[3] == 0));
    }

    #[test]
    fn scaled_converts_96dpi_units() {
        assert_eq!(scaled(18.0, 1.0), 18.0);
        assert_eq!(scaled(18.0, 1.5), 27.0);
        assert_eq!(scaled(18.0, 0.0), 9.0, "scale is floored, never zero");
    }
}
