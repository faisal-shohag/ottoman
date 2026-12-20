//! The annotation overlay: Ottoman draws on the user's screen — a circle around a control, an arrow to it, a
//! highlight box, a short label — to show or teach instead of clicking ("guide mode"), or to narrate what it is
//! about to do. One click-through layered window over the primary monitor on its own thread, following the
//! pointer/orb patterns: per-pixel alpha, software rendering, never activated, transparent pixels let clicks
//! through (`WS_EX_TRANSPARENT`, so it can never block the user's input).
//!
//! It is excluded from screen capture (`WDA_EXCLUDEFROMCAPTURE`), so Ottoman never reads its own drawings back
//! in a screenshot or live frame and cannot retrigger itself. Annotations fade in, pulse gently, expire on
//! their own, and clear instantly on Stop (the abort path calls [`clear`]).

use std::{
    sync::{LazyLock, Mutex},
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::Gdi::{
            AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
            DT_CALCRECT, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, FW_SEMIBOLD, GetDC, HDC,
            ReleaseDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetSystemMetrics, MSG, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE,
            SW_SHOWNOACTIVATE, SetTimer, SetWindowDisplayAffinity, ShowWindow, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE,
            WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
        },
    },
    core::w,
};

/// Annotation colours the model can pick by name.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Color {
    Teal,
    Amber,
    Red,
    Blue,
    Green,
    White,
}

impl Color {
    pub fn parse(name: Option<&str>) -> Color {
        match name.map(|n| n.trim().to_lowercase()).as_deref() {
            Some("amber" | "orange" | "yellow") => Color::Amber,
            Some("red") => Color::Red,
            Some("blue") => Color::Blue,
            Some("green") => Color::Green,
            Some("white") => Color::White,
            _ => Color::Teal,
        }
    }

    fn rgb(self) -> [f32; 3] {
        let hex = match self {
            Color::Teal => crate::theme::TEAL,
            Color::Amber => 0xF59E0B,
            Color::Red => 0xEF4444,
            Color::Blue => 0x3B82F6,
            Color::Green => 0x22C55E,
            Color::White => 0xFFFFFF,
        };
        [((hex >> 16) & 255) as f32 / 255.0, ((hex >> 8) & 255) as f32 / 255.0, (hex & 255) as f32 / 255.0]
    }
}

/// One drawing on the overlay, in screen pixels.
#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    /// Ellipse outline around a centre point (radii in pixels), gently pulsing.
    Circle { centre: (f32, f32), radius: (f32, f32) },
    /// Curved-feeling straight arrow from one point to the target point, with a head at the target.
    Arrow { from: (f32, f32), to: (f32, f32) },
    /// Rounded rectangle outline with a soft fill (left, top, width, height).
    Highlight { rect: (f32, f32, f32, f32) },
    /// A text bubble whose tail points at `at`; the bubble sits above it (below near the top edge).
    Label { at: (f32, f32), text: String },
}

#[derive(Clone, Debug)]
struct Annotation {
    shape: Shape,
    color: Color,
    born: Instant,
    expires: Instant,
}

impl Annotation {
    /// Opacity now: quick fade in, fade out over the last half second, 0 once expired.
    fn alpha(&self, now: Instant) -> f32 {
        if now >= self.expires {
            return 0.0;
        }
        let age = now.duration_since(self.born).as_secs_f32();
        let left = self.expires.duration_since(now).as_secs_f32();
        (age / 0.18).min(1.0) * (left / 0.5).min(1.0)
    }

    /// Screen-space bounding box (left, top, right, bottom), padded for stroke, shadow and pulse.
    fn bounds(&self) -> (f32, f32, f32, f32) {
        let pad = 26.0;
        match &self.shape {
            Shape::Circle { centre, radius } => (centre.0 - radius.0 - pad, centre.1 - radius.1 - pad, centre.0 + radius.0 + pad, centre.1 + radius.1 + pad),
            Shape::Arrow { from, to } => (from.0.min(to.0) - pad, from.1.min(to.1) - pad, from.0.max(to.0) + pad, from.1.max(to.1) + pad),
            Shape::Highlight { rect } => (rect.0 - pad, rect.1 - pad, rect.0 + rect.2 + pad, rect.1 + rect.3 + pad),
            Shape::Label { at, text } => {
                let (bw, bh) = label_size(text);
                (at.0 - bw / 2.0 - pad, at.1 - bh - 64.0 - pad, at.0 + bw / 2.0 + pad, at.1 + bh + 64.0 + pad)
            }
        }
    }
}

/// Bubble size for a label: width from the text length (the GDI mask ellipsises past the cap), fixed height.
fn label_size(text: &str) -> (f32, f32) {
    // Glass bubble: room for the colour dot plus generous padding, like Skydive's text bubbles.
    let w = (text.chars().count() as f32 * 7.6 + 52.0).clamp(96.0, 440.0);
    (w, 38.0)
}

/// Where a label bubble goes for a target point: centred above it, flipped below near the top of the screen,
/// clamped inside the screen. Returns (left, top, width, height).
fn label_rect(at: (f32, f32), text: &str, screen: (f32, f32)) -> (f32, f32, f32, f32) {
    let (bw, bh) = label_size(text);
    let gap = 18.0;
    let mut top = at.1 - gap - bh;
    if top < 8.0 {
        top = at.1 + gap;
    }
    let left = (at.0 - bw / 2.0).clamp(8.0, (screen.0 - bw - 8.0).max(8.0));
    let top = top.clamp(8.0, (screen.1 - bh - 8.0).max(8.0));
    (left, top, bw, bh)
}

static ANNOTATIONS: LazyLock<Mutex<Vec<Annotation>>> = LazyLock::new(|| Mutex::new(Vec::new()));
/// Most drawings at once; older ones drop off so the screen never fills with stale marks.
const MAX_ANNOTATIONS: usize = 12;

/// Draws one annotation for `seconds` (clamped 1-30). Replaces nothing; call [`clear`] first for a fresh set.
pub fn annotate(shape: Shape, color: Color, seconds: f32) {
    let now = Instant::now();
    let mut list = ANNOTATIONS.lock().unwrap();
    list.retain(|a| a.expires > now);
    list.push(Annotation { shape, color, born: now, expires: now + Duration::from_secs_f32(seconds.clamp(1.0, 30.0)) });
    if list.len() > MAX_ANNOTATIONS {
        let drop = list.len() - MAX_ANNOTATIONS;
        list.drain(..drop);
    }
}

/// Removes every annotation at once (Stop, a new task, or the model asking).
pub fn clear() {
    ANNOTATIONS.lock().unwrap().clear();
}

/// How many annotations are currently live (for tool results and tests).
pub fn live_count() -> usize {
    let now = Instant::now();
    ANNOTATIONS.lock().unwrap().iter().filter(|a| a.expires > now).count()
}

/// Starts the overlay window thread. Call once; annotations drawn before it starts simply appear when it does.
pub fn start() {
    thread::spawn(|| {
        if let Err(e) = run() {
            tracing::warn!("Ottoman's annotation overlay is unavailable: {e}");
        }
    });
}

struct Canvas {
    hwnd: HWND,
    dc: HDC,
    bits: *mut u8,
    w: i32,
    h: i32,
    shown: bool,
    /// Last frame's drawn region, so it can be erased when annotations move or expire.
    dirty: Option<(i32, i32, i32, i32)>,
}

thread_local! {
    static CANVAS: std::cell::RefCell<Option<Canvas>> = const { std::cell::RefCell::new(None) };
}

fn run() -> Result<(), String> {
    // SAFETY: window, DIB and timer creation on this thread, which pumps messages for them until the process ends.
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: instance.into(), lpszClassName: w!("OttomanOverlay"), ..Default::default() };
        RegisterClassW(&class);
        let (w, h) = (GetSystemMetrics(SM_CXSCREEN).max(1), GetSystemMetrics(SM_CYSCREEN).max(1));
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("OttomanOverlay"),
            w!(""),
            WS_POPUP,
            0,
            0,
            w,
            h,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| e.to_string())?;
        // The model must never see its own drawings: excluded from screenshots and live frames alike.
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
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
        SelectObject(dc, bitmap.into());
        CANVAS.with(|c| *c.borrow_mut() = Some(Canvas { hwnd, dc, bits: bits as *mut u8, w, h, shown: false, dirty: None }));
        SetTimer(Some(hwnd), 1, 33, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == windows::Win32::UI::WindowsAndMessaging::WM_TIMER {
        tick();
        return LRESULT(0);
    }
    // SAFETY: default handling; the window is click-through, so input never reaches it anyway.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

fn tick() {
    let now = Instant::now();
    let live: Vec<Annotation> = {
        let mut list = ANNOTATIONS.lock().unwrap();
        list.retain(|a| a.expires > now);
        list.clone()
    };
    CANVAS.with(|c| {
        let mut slot = c.borrow_mut();
        let Some(canvas) = slot.as_mut() else { return };
        if live.is_empty() {
            if canvas.shown {
                // SAFETY: our own window.
                unsafe {
                    let _ = ShowWindow(canvas.hwnd, SW_HIDE);
                }
                canvas.shown = false;
                canvas.dirty = None;
            }
            return;
        }
        // Redraw only the union of the annotations' bounds (plus last frame's, to erase), not the whole screen.
        let mut region: Option<(f32, f32, f32, f32)> = canvas.dirty.map(|(l, t, r, b)| (l as f32, t as f32, r as f32, b as f32));
        for a in &live {
            let b = a.bounds();
            region = Some(match region {
                None => b,
                Some(r) => (r.0.min(b.0), r.1.min(b.1), r.2.max(b.2), r.3.max(b.3)),
            });
        }
        let (l, t, r, b) = region.unwrap_or((0.0, 0.0, 0.0, 0.0));
        let rect = (
            (l.floor() as i32).clamp(0, canvas.w),
            (t.floor() as i32).clamp(0, canvas.h),
            (r.ceil() as i32).clamp(0, canvas.w),
            (b.ceil() as i32).clamp(0, canvas.h),
        );
        // SAFETY: our own DIB of w*h 32-bit pixels.
        let px = unsafe { std::slice::from_raw_parts_mut(canvas.bits, (canvas.w * canvas.h * 4) as usize) };
        render(px, canvas.w as usize, rect, &live, now, (canvas.w as f32, canvas.h as f32));
        canvas.dirty = Some(rect);
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8, ..Default::default() };
        // SAFETY: our own layered window and DC.
        unsafe {
            let _ = UpdateLayeredWindow(
                canvas.hwnd,
                None,
                Some(&POINT { x: 0, y: 0 }),
                Some(&SIZE { cx: canvas.w, cy: canvas.h }),
                Some(canvas.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            if !canvas.shown {
                let _ = ShowWindow(canvas.hwnd, SW_SHOWNOACTIVATE);
                canvas.shown = true;
            }
        }
    });
}

/// Coverage of a pixel by a shape from its signed distance (negative inside), antialiased over one pixel.
fn cover(sd: f32) -> f32 {
    (0.5 - sd).clamp(0.0, 1.0)
}

/// Signed distance to a capsule (rounded segment) from `a` to `b` with radius `r`.
fn capsule(p: (f32, f32), a: (f32, f32), b: (f32, f32), r: f32) -> f32 {
    let (pa, ba) = ((p.0 - a.0, p.1 - a.1), (b.0 - a.0, b.1 - a.1));
    let denom = ba.0 * ba.0 + ba.1 * ba.1;
    let h = if denom <= 0.0 { 0.0 } else { ((pa.0 * ba.0 + pa.1 * ba.1) / denom).clamp(0.0, 1.0) };
    ((pa.0 - ba.0 * h).powi(2) + (pa.1 - ba.1 * h).powi(2)).sqrt() - r
}

/// Signed distance to a rounded rectangle (left, top, width, height) with corner radius `r`.
fn rounded_rect(p: (f32, f32), rect: (f32, f32, f32, f32), r: f32) -> f32 {
    let c = (rect.0 + rect.2 / 2.0, rect.1 + rect.3 / 2.0);
    let q = ((p.0 - c.0).abs() - (rect.2 / 2.0 - r), (p.1 - c.1).abs() - (rect.3 / 2.0 - r));
    let outside = (q.0.max(0.0).powi(2) + q.1.max(0.0).powi(2)).sqrt();
    outside + q.0.max(q.1).min(0.0) - r
}

/// Paints `color` at `alpha` over a premultiplied pixel.
fn over(px: &mut [f32; 4], color: [f32; 3], alpha: f32) {
    if alpha <= 0.0 {
        return;
    }
    let keep = 1.0 - alpha;
    for i in 0..3 {
        px[i] = color[i] * alpha + px[i] * keep;
    }
    px[3] = alpha + px[3] * keep;
}

/// One annotation's paint at pixel `p`: (colour, alpha) layers in order, shadow first.
fn paint(a: &Annotation, p: (f32, f32), now: Instant, screen: (f32, f32), label_mask: Option<&TextMask>, label_at: (f32, f32)) -> [f32; 4] {
    let alpha = a.alpha(now);
    let mut c = [0.0f32; 4];
    if alpha <= 0.0 {
        return c;
    }
    let col = a.color.rgb();
    let age = now.duration_since(a.born).as_secs_f32();
    match &a.shape {
        Shape::Circle { centre, radius } => {
            // Gentle pulse so the eye finds it; the ring itself stays on the target.
            let pulse = 1.0 + 0.045 * (age * std::f32::consts::TAU / 1.6).sin();
            let (rx, ry) = (radius.0 * pulse, radius.1 * pulse);
            let d = (((p.0 - centre.0) / rx).powi(2) + ((p.1 - centre.1) / ry).powi(2)).sqrt();
            let ring = ((d - 1.0) * rx.min(ry)).abs();
            over(&mut c, [0.0; 3], cover(ring - 4.5) * 0.35 * alpha);
            over(&mut c, [1.0; 3], cover(ring - 3.4) * 0.95 * alpha);
            over(&mut c, col, cover(ring - 1.9) * alpha);
            // A soft fill inside so the target reads as selected, not just outlined.
            if d < 1.0 {
                over(&mut c, col, 0.10 * alpha * (1.0 - d));
            }
        }
        Shape::Arrow { from, to } => {
            let dir = (to.0 - from.0, to.1 - from.1);
            let len = dir.0.hypot(dir.1).max(1.0);
            let u = (dir.0 / len, dir.1 / len);
            let tip = (to.0 - u.0 * 6.0, to.1 - u.1 * 6.0);
            let shaft_end = (tip.0 - u.0 * 16.0, tip.1 - u.1 * 16.0);
            let perp = (-u.1, u.0);
            let wing = |s: f32| (shaft_end.0 + perp.0 * 9.0 * s, shaft_end.1 + perp.1 * 9.0 * s);
            over(&mut c, [0.0; 3], cover(capsule(p, *from, shaft_end, 4.6)) * 0.35 * alpha);
            over(&mut c, [1.0; 3], cover(capsule(p, *from, shaft_end, 3.6)) * 0.95 * alpha);
            over(&mut c, col, cover(capsule(p, *from, shaft_end, 2.2)) * alpha);
            for s in [1.0, -1.0] {
                over(&mut c, [1.0; 3], cover(capsule(p, tip, wing(s), 3.4)) * 0.95 * alpha);
                over(&mut c, col, cover(capsule(p, tip, wing(s), 2.1)) * alpha);
            }
            // A dot where the arrow starts, so short arrows still read as pointing.
            let d0 = (p.0 - from.0).hypot(p.1 - from.1);
            over(&mut c, col, cover(d0 - 4.0) * alpha);
        }
        Shape::Highlight { rect } => {
            let sd = rounded_rect(p, *rect, 8.0);
            over(&mut c, col, cover(sd) * 0.14 * alpha);
            over(&mut c, [0.0; 3], cover(sd.abs() - 4.2) * 0.30 * alpha);
            over(&mut c, [1.0; 3], cover(sd.abs() - 3.2) * 0.9 * alpha);
            over(&mut c, col, cover(sd.abs() - 1.8) * alpha);
        }
        Shape::Label { at, text } => {
            let rect = label_rect(*at, text, screen);
            let sd = rounded_rect(p, rect, 14.0);
            // Soft shadow, dark-glass gradient, hairline border tinted with the annotation colour.
            let sh = rounded_rect((p.0, p.1 - 3.0), rect, 14.0);
            over(&mut c, [0.0; 3], (1.0 - (sh / 10.0).clamp(0.0, 1.0)) * 0.34 * alpha);
            let v = ((p.1 - rect.1) / rect.3.max(1.0)).clamp(0.0, 1.0);
            over(&mut c, crate::theme::mix(crate::theme::CARD, crate::theme::BG, v), cover(sd) * 0.90 * alpha);
            over(&mut c, col, cover(sd.abs() - 0.7) * 0.75 * alpha);
            if p.1 < rect.1 + 2.0 {
                over(&mut c, [1.0; 3], cover(sd) * 0.10 * alpha);
            }
            // Colour dot at the bubble's left, echoing the ring/arrow it labels.
            let d_dot = (p.0 - (rect.0 + 17.0)).hypot(p.1 - (rect.1 + rect.3 / 2.0));
            over(&mut c, col, cover(d_dot - 4.0) * alpha);
            // Tail from the bubble edge to the target point.
            let tail_from = (at.0.clamp(rect.0 + 14.0, rect.0 + rect.2 - 14.0), if rect.1 > at.1 { rect.1 } else { rect.1 + rect.3 });
            over(&mut c, col, cover(capsule(p, tail_from, *at, 1.6)) * 0.9 * alpha);
            let d0 = (p.0 - at.0).hypot(p.1 - at.1);
            over(&mut c, col, cover(d0 - 3.5) * alpha);
            if let Some(mask) = label_mask {
                let (mx, my) = (p.0 - label_at.0, p.1 - label_at.1);
                if mx >= 0.0 && my >= 0.0 && (mx as usize) < mask.w && (my as usize) < mask.h {
                    let cov = mask.mask[my as usize * mask.w + mx as usize] as f32 / 255.0;
                    over(&mut c, [1.0; 3], cov * alpha);
                }
            }
        }
    }
    c
}

struct TextMask {
    w: usize,
    h: usize,
    mask: Vec<u8>,
}

/// A cached label mask and where its top-left corner goes.
type MaskAt = (std::rc::Rc<TextMask>, (f32, f32));

/// Draws `text` in white on black with grayscale antialiasing and keeps the coverage (the orb's approach).
fn text_mask(text: &str, max_w: i32, h: i32) -> Option<TextMask> {
    // SAFETY: GDI calls on our own memory DC/DIB, freed before returning.
    unsafe {
        let screen_dc = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen_dc));
        ReleaseDC(None, screen_dc);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: max_w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(dc);
            return None;
        };
        SelectObject(dc, bitmap.into());
        let font = crate::fonts::ui(15, FW_SEMIBOLD.0 as i32, ANTIALIASED_QUALITY);
        SelectObject(dc, font.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0x00FF_FFFF));
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let mut calc = RECT { left: 0, top: 0, right: max_w, bottom: h };
        DrawTextW(dc, &mut wide, &mut calc, DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS | DT_CALCRECT);
        let used = calc.right.clamp(1, max_w);
        let mut r = RECT { left: 0, top: 0, right: used, bottom: h };
        DrawTextW(dc, &mut wide, &mut r, DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS | DT_LEFT);
        let pixels = std::slice::from_raw_parts(bits as *const u8, (max_w * h * 4) as usize);
        let mut mask = vec![0u8; (used * h) as usize];
        for y in 0..h as usize {
            for x in 0..used as usize {
                mask[y * used as usize + x] = pixels[(y * max_w as usize + x) * 4 + 1];
            }
        }
        let _ = DeleteObject(font.into());
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        Some(TextMask { w: used as usize, h: h as usize, mask })
    }
}

thread_local! {
    static MASK_CACHE: std::cell::RefCell<std::collections::HashMap<(String, i32, i32), std::rc::Rc<TextMask>>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

fn cached_mask(text: &str, max_w: i32, h: i32) -> Option<std::rc::Rc<TextMask>> {
    MASK_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() > 32 {
            cache.clear();
        }
        let key = (text.to_string(), max_w, h);
        if let Some(m) = cache.get(&key) {
            return Some(m.clone());
        }
        let mask = std::rc::Rc::new(text_mask(text, max_w, h)?);
        cache.insert(key, mask.clone());
        Some(mask)
    })
}

/// Renders the annotations into the premultiplied BGRA buffer, only inside `rect` (the rest is left as-is;
/// the caller includes last frame's region so expired drawings are erased).
fn render(px: &mut [u8], stride: usize, rect: (i32, i32, i32, i32), live: &[Annotation], now: Instant, screen: (f32, f32)) {
    // Label text masks are cached by text, not rebuilt per frame or per pixel.
    let masks: Vec<Option<MaskAt>> = live
        .iter()
        .map(|a| match &a.shape {
            Shape::Label { at, text } => {
                let r = label_rect(*at, text, screen);
                let inner_w = (r.2 - 48.0).max(10.0) as i32;
                cached_mask(text, inner_w, r.3 as i32).map(|m| {
                    // Text sits right of the colour dot, centred in the remaining space.
                    let x = r.0 + 30.0 + ((r.2 - 30.0 - m.w as f32) / 2.0).max(0.0);
                    (m, (x, r.1))
                })
            }
            _ => None,
        })
        .collect();
    for y in rect.1..rect.3 {
        for x in rect.0..rect.2 {
            let p = (x as f32 + 0.5, y as f32 + 0.5);
            let mut c = [0.0f32; 4];
            for (a, mask) in live.iter().zip(&masks) {
                let (mask_ref, mask_at) = match mask {
                    Some((m, at)) => (Some(m.as_ref()), *at),
                    None => (None, (0.0, 0.0)),
                };
                let layer = paint(a, p, now, screen, mask_ref, mask_at);
                // Composite this annotation over what is already there.
                let keep = 1.0 - layer[3];
                for i in 0..3 {
                    c[i] = layer[i] + c[i] * keep;
                }
                c[3] = layer[3] + c[3] * keep;
            }
            let i = (y as usize * stride + x as usize) * 4;
            px[i] = (c[2] * 255.0) as u8;
            px[i + 1] = (c[1] * 255.0) as u8;
            px[i + 2] = (c[0] * 255.0) as u8;
            px[i + 3] = (c[3] * 255.0) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ann(shape: Shape, born: Instant, secs: f32) -> Annotation {
        Annotation { shape, color: Color::Teal, born, expires: born + Duration::from_secs_f32(secs) }
    }

    #[test]
    fn colours_parse_with_teal_default() {
        assert_eq!(Color::parse(Some("amber")), Color::Amber);
        assert_eq!(Color::parse(Some(" RED ")), Color::Red);
        assert_eq!(Color::parse(Some("purple")), Color::Teal);
        assert_eq!(Color::parse(None), Color::Teal);
    }

    #[test]
    fn alpha_fades_in_out_and_expires() {
        let t0 = Instant::now();
        let a = ann(Shape::Circle { centre: (100.0, 100.0), radius: (40.0, 30.0) }, t0, 4.0);
        assert_eq!(a.alpha(t0), 0.0);
        assert!(a.alpha(t0 + Duration::from_millis(500)) > 0.99);
        let fading = a.alpha(t0 + Duration::from_millis(3800));
        assert!(fading > 0.0 && fading < 0.6, "{fading}");
        assert_eq!(a.alpha(t0 + Duration::from_secs(4)), 0.0);
        assert_eq!(a.alpha(t0 + Duration::from_secs(9)), 0.0);
    }

    #[test]
    fn label_bubble_flips_and_clamps() {
        let screen = (1920.0, 1080.0);
        let above = label_rect((960.0, 500.0), "Click here", screen);
        assert!(above.1 + above.3 < 500.0, "bubble above the target: {above:?}");
        let below = label_rect((960.0, 30.0), "Click here", screen);
        assert!(below.1 > 30.0, "near the top edge the bubble flips below: {below:?}");
        let left = label_rect((10.0, 500.0), "A longer label for this control", screen);
        assert!(left.0 >= 8.0, "clamped inside the left edge: {left:?}");
        let right = label_rect((1910.0, 500.0), "A longer label for this control", screen);
        assert!(right.0 + right.2 <= 1920.0 - 8.0 + 0.5, "clamped inside the right edge: {right:?}");
    }

    #[test]
    fn bounds_cover_the_shape() {
        let t0 = Instant::now();
        let a = ann(Shape::Arrow { from: (100.0, 200.0), to: (400.0, 150.0) }, t0, 5.0);
        let (l, t, r, b) = a.bounds();
        assert!(l < 100.0 && t < 150.0 && r > 400.0 && b > 200.0, "{:?}", a.bounds());
        let h = ann(Shape::Highlight { rect: (50.0, 60.0, 200.0, 40.0) }, t0, 5.0);
        let (l, t, r, b) = h.bounds();
        assert!(l < 50.0 && t < 60.0 && r > 250.0 && b > 100.0);
    }

    #[test]
    fn render_paints_ring_and_leaves_corners_clear() {
        let t0 = Instant::now() - Duration::from_secs(1);
        let live = vec![ann(Shape::Circle { centre: (100.0, 100.0), radius: (40.0, 40.0) }, t0, 10.0)];
        let (w, h) = (200usize, 200usize);
        let mut px = vec![0u8; w * h * 4];
        render(&mut px, w, (0, 0, w as i32, h as i32), &live, Instant::now(), (w as f32, h as f32));
        let at = |x: usize, y: usize| {
            let i = (y * w + x) * 4;
            [px[i], px[i + 1], px[i + 2], px[i + 3]]
        };
        assert_eq!(at(2, 2)[3], 0, "clear corner");
        // On the ring (rightmost point of the circle, allowing for the pulse): mostly opaque teal.
        let ring = (130..150).map(|x| at(x, 100)).max_by_key(|p| p[3]).unwrap();
        assert!(ring[3] > 200 && ring[1] > ring[2], "teal ring {ring:?}");
        assert!(px.chunks(4).all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]), "premultiplied");
    }

    #[test]
    fn annotate_caps_and_clear_empties() {
        clear();
        for i in 0..(MAX_ANNOTATIONS + 5) {
            annotate(Shape::Circle { centre: (i as f32, 0.0), radius: (10.0, 10.0) }, Color::Teal, 5.0);
        }
        assert_eq!(live_count(), MAX_ANNOTATIONS);
        clear();
        assert_eq!(live_count(), 0);
    }
}
