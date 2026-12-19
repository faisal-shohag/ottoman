//! Ottoman's own pointer: a rounded arrow in the brand teal that glides to each control Ottoman acts on in desktop
//! apps and ripples when it clicks, so the user always sees where Ottoman is working. The user's own mouse is not
//! moved by it.
//!
//! It is a small layered window on its own thread: click-through (WS_EX_TRANSPARENT, so `WindowFromPoint` sees the
//! app under it), never activated and excluded from screen captures. It is always on screen while enabled, resting
//! where it last acted (bottom right of the main screen at first). Points are in the same
//! screen coordinates as `SetCursorPos` (the thread keeps the process's DPI awareness).

use std::{
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM},
        Graphics::Gdi::{
            AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, GetDC, ReleaseDC,
            SelectObject,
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

/// Window size and where the arrow's tip sits in it (room around the tip for the click ripple).
const SIZE_PX: i32 = 72;
const TIP: f32 = 26.0;

static ENABLED: AtomicBool = AtomicBool::new(false);

struct Glide {
    from: (f32, f32),
    to: (f32, f32),
    start: Instant,
    dur: Duration,
    tap: Option<Instant>,
    shown: bool,
    /// Where the window was last drawn, and whether a ripple was in it, to skip redrawing a resting pointer.
    drawn: Option<(i32, i32, bool)>,
}

/// What the pointer window should do on this tick. While enabled it is always visible, resting where it last acted.
#[derive(Debug, PartialEq)]
enum Action {
    Idle,
    Hide,
    Frame { pos: (f32, f32), ripple: Option<f32>, reveal: bool },
}

static GLIDE: LazyLock<Mutex<Glide>> = LazyLock::new(|| {
    let now = Instant::now();
    Mutex::new(Glide { from: (0.0, 0.0), to: (0.0, 0.0), start: now, dur: Duration::ZERO, tap: None, shown: false, drawn: None })
});

fn ease(t: f32) -> f32 {
    if t < 0.5 { 4.0 * t * t * t } else { 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0 }
}

impl Glide {
    fn at(&self, now: Instant) -> (f32, f32) {
        let t = if self.dur.is_zero() { 1.0 } else { (now.duration_since(self.start).as_secs_f32() / self.dur.as_secs_f32()).min(1.0) };
        let e = ease(t);
        (self.from.0 + (self.to.0 - self.from.0) * e, self.from.1 + (self.to.1 - self.from.1) * e)
    }

    /// Decides what to draw now: hidden only when disabled, otherwise always on screen (redrawn only when it moves or
    /// ripples).
    fn plan(&mut self, enabled: bool, now: Instant) -> Action {
        if !enabled {
            if !self.shown {
                return Action::Idle;
            }
            self.shown = false;
            self.drawn = None;
            return Action::Hide;
        }
        let ripple = self.tap.map(|t| now.duration_since(t).as_secs_f32() / 0.45).filter(|a| *a < 1.0);
        if ripple.is_none() {
            self.tap = None;
        }
        let pos = self.at(now);
        let key = ((pos.0 - TIP).round() as i32, (pos.1 - TIP).round() as i32, ripple.is_some());
        if self.shown && ripple.is_none() && self.drawn == Some(key) {
            return Action::Idle;
        }
        let reveal = !self.shown;
        self.shown = true;
        self.drawn = Some(key);
        Action::Frame { pos, ripple, reveal }
    }
}

/// Travel time for a glide: quick for short hops, never slower than half a second.
pub fn travel(dist: f32) -> Duration {
    Duration::from_millis((140.0 + dist * 0.35).min(480.0) as u64)
}

/// Shows or hides the pointer (Settings: "Ottoman's pointer").
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::SeqCst);
}

/// Glides the pointer to screen point (x, y) and returns how long until it arrives (zero when the pointer is off).
pub fn glide(x: i32, y: i32) -> Duration {
    if !ENABLED.load(Ordering::SeqCst) {
        return Duration::ZERO;
    }
    let now = Instant::now();
    let mut g = GLIDE.lock().unwrap();
    let to = (x as f32, y as f32);
    let from = g.at(now);
    let dist = (to.0 - from.0).hypot(to.1 - from.1);
    let dur = if dist < 1.0 { Duration::ZERO } else { travel(dist) };
    (g.from, g.to, g.start, g.dur) = (from, to, now, dur);
    dur
}

/// A click at the pointer's target: a ripple at the tip.
pub fn tap() {
    if !ENABLED.load(Ordering::SeqCst) {
        return;
    }
    let mut g = GLIDE.lock().unwrap();
    let now = Instant::now();
    g.tap = Some(now);
}

/// Glides to (x, y) and waits until the pointer is there, so the action lands as it arrives.
pub fn glide_wait(x: i32, y: i32) {
    thread::sleep(glide(x, y));
}

/// Starts the pointer's window thread. Call once.
pub fn start(enabled: bool) {
    set_enabled(enabled);
    // SAFETY: plain metric queries.
    let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let rest = ((w - 140) as f32, (h - 180) as f32);
    {
        let mut g = GLIDE.lock().unwrap();
        (g.from, g.to) = (rest, rest);
    }
    thread::spawn(|| {
        if let Err(e) = run() {
            tracing::warn!("Ottoman's pointer is unavailable: {e}");
        }
    });
}

fn run() -> Result<(), String> {
    // SAFETY: window, DIB and timer creation on this thread, which pumps messages for them until the process ends.
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: instance.into(), lpszClassName: w!("OttomanPointer"), ..Default::default() };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("OttomanPointer"),
            w!(""),
            WS_POPUP,
            0,
            0,
            SIZE_PX,
            SIZE_PX,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| e.to_string())?;
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
        ReleaseDC(None, screen);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: SIZE_PX,
                biHeight: -SIZE_PX,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0).map_err(|e| e.to_string())?;
        SelectObject(dc, bitmap.into());
        CANVAS.with(|c| *c.borrow_mut() = Some((hwnd, dc, bits as *mut u8)));
        SetTimer(Some(hwnd), 1, 15, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

thread_local! {
    static CANVAS: std::cell::RefCell<Option<(HWND, windows::Win32::Graphics::Gdi::HDC, *mut u8)>> = const { std::cell::RefCell::new(None) };
}

extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == windows::Win32::UI::WindowsAndMessaging::WM_TIMER {
        tick();
        return LRESULT(0);
    }
    // SAFETY: default handling.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

fn tick() {
    let action = GLIDE.lock().unwrap().plan(ENABLED.load(Ordering::SeqCst), Instant::now());
    if action == Action::Idle {
        return;
    }
    CANVAS.with(|c| {
        let Some((hwnd, dc, bits)) = *c.borrow() else { return };
        // SAFETY: our own window, DC and DIB (SIZE_PX² 32-bit pixels).
        unsafe {
            let Action::Frame { pos, ripple, reveal } = action else {
                let _ = ShowWindow(hwnd, SW_HIDE);
                return;
            };
            let px = std::slice::from_raw_parts_mut(bits, (SIZE_PX * SIZE_PX * 4) as usize);
            draw(px, SIZE_PX as usize, ripple);
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8, ..Default::default() };
            let at = POINT { x: (pos.0 - TIP).round() as i32, y: (pos.1 - TIP).round() as i32 };
            let _ = UpdateLayeredWindow(
                hwnd,
                None,
                Some(&at),
                Some(&SIZE { cx: SIZE_PX, cy: SIZE_PX }),
                Some(dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            if reveal {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }
    });
}

/// The arrow's outline (tip, right wing, notch, bottom wing) relative to the tip, like the reference cursor.
const ARROW: [(f32, f32); 4] = [(1.5, 1.5), (21.0, 8.8), (12.6, 12.6), (8.8, 21.0)];

/// Signed distance from `p` to a polygon (negative inside).
fn polygon(p: (f32, f32), v: &[(f32, f32)]) -> f32 {
    let mut d = f32::MAX;
    let mut inside = false;
    let n = v.len();
    for i in 0..n {
        let (a, b) = (v[i], v[(i + n - 1) % n]);
        let (ex, ey) = (b.0 - a.0, b.1 - a.1);
        let (wx, wy) = (p.0 - a.0, p.1 - a.1);
        let h = ((wx * ex + wy * ey) / (ex * ex + ey * ey)).clamp(0.0, 1.0);
        d = d.min((wx - ex * h).powi(2) + (wy - ey * h).powi(2));
        if (a.1 > p.1) != (b.1 > p.1) && p.0 < (b.0 - a.0) * (p.1 - a.1) / (b.1 - a.1) + a.0 {
            inside = !inside;
        }
    }
    if inside { -d.sqrt() } else { d.sqrt() }
}

/// One frame into premultiplied BGRA: soft shadow, white rim, teal body lit from the top left, optional ripple.
fn draw(out: &mut [u8], size: usize, ripple: Option<f32>) {
    const TEAL: [f32; 3] = [0x14 as f32 / 255.0, 0xB8 as f32 / 255.0, 0xA6 as f32 / 255.0];
    const DEEP: [f32; 3] = [0x0F as f32 / 255.0, 0x76 as f32 / 255.0, 0x6E as f32 / 255.0];
    let cover = |sd: f32| (0.5 - sd).clamp(0.0, 1.0);
    for y in 0..size {
        for x in 0..size {
            let p = (x as f32 + 0.5 - TIP, y as f32 + 0.5 - TIP);
            let mut c = [0.0f32; 4];
            let mut over = |col: [f32; 3], a: f32| {
                if a > 0.0 {
                    for i in 0..3 {
                        c[i] = col[i] * a + c[i] * (1.0 - a);
                    }
                    c[3] = a + c[3] * (1.0 - a);
                }
            };
            if let Some(age) = ripple {
                let r = 6.0 + 18.0 * (1.0 - (1.0 - age).powi(2));
                let d = (p.0 * p.0 + p.1 * p.1).sqrt();
                over(TEAL, cover((d - r).abs() - 1.4) * (1.0 - age) * 0.9);
            }
            // Rounded corners: the outline grown by 1.2 px.
            let sd = polygon(p, &ARROW) - 1.2;
            let shadow = polygon((p.0 - 0.8, p.1 - 2.0), &ARROW) - 1.2;
            over([0.0; 3], (1.0 - (shadow / 3.5).clamp(0.0, 1.0)) * 0.32);
            over([1.0; 3], cover(sd - 1.8));
            let lit = ((p.0 + p.1) / 30.0).clamp(0.0, 1.0);
            let body = [TEAL[0] + (DEEP[0] - TEAL[0]) * lit, TEAL[1] + (DEEP[1] - TEAL[1]) * lit, TEAL[2] + (DEEP[2] - TEAL[2]) * lit];
            over(body, cover(sd));
            let i = (y * size + x) * 4;
            out[i] = (c[2] * 255.0) as u8;
            out[i + 1] = (c[1] * 255.0) as u8;
            out[i + 2] = (c[0] * 255.0) as u8;
            out[i + 3] = (c[3] * 255.0) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_an_opaque_arrow_with_a_white_rim_and_clear_corners() {
        let n = SIZE_PX as usize;
        let mut px = vec![0u8; n * n * 4];
        draw(&mut px, n, None);
        let at = |x: f32, y: f32| {
            let i = (((y + TIP) as usize) * n + (x + TIP) as usize) * 4;
            [px[i], px[i + 1], px[i + 2], px[i + 3]]
        };
        let body = at(8.0, 8.0);
        assert_eq!(body[3], 255);
        assert!(body[1] > body[2] && body[1] > 100, "teal body {body:?}");
        assert_eq!(at(-20.0, -20.0)[3], 0, "clear corner");
        assert!(px.chunks(4).any(|p| p[3] == 255 && p.iter().all(|c| *c > 235)), "white rim");
        assert!(px.chunks(4).all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]), "premultiplied");
    }

    /// Writes the pointer (with a ripple) to the PNG path in OTTOMAN_POINTER_PNG, for a look.
    #[test]
    #[ignore]
    fn preview() {
        let n = SIZE_PX as usize;
        let mut px = vec![0u8; n * n * 4];
        draw(&mut px, n, Some(0.35));
        let rgba: Vec<u8> = px.chunks(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
        let img = image::RgbaImage::from_raw(n as u32, n as u32, rgba).unwrap();
        image::imageops::resize(&img, n as u32 * 4, n as u32 * 4, image::imageops::FilterType::Nearest)
            .save(std::env::var("OTTOMAN_POINTER_PNG").unwrap())
            .unwrap();
    }

    #[test]
    fn glides_ease_and_end_on_target() {
        let g = Glide {
            from: (0.0, 0.0),
            to: (100.0, 50.0),
            start: Instant::now() - Duration::from_secs(1),
            dur: Duration::from_millis(300),
            tap: None,
            shown: true,
            drawn: None,
        };
        assert_eq!(g.at(Instant::now()), (100.0, 50.0));
        assert!(travel(10.0) < travel(800.0) && travel(5000.0) <= Duration::from_millis(480));
        assert!(ease(0.25) < 0.25 && ease(0.75) > 0.75);
    }

    #[test]
    fn stays_visible_at_rest_and_hides_only_when_disabled() {
        let rest = (1754.0, 874.0);
        let mut g = Glide { from: rest, to: rest, start: Instant::now(), dur: Duration::ZERO, tap: None, shown: false, drawn: None };
        let now = Instant::now();
        assert!(matches!(g.plan(true, now), Action::Frame { reveal: true, ripple: None, .. }), "first frame is shown at rest");
        assert_eq!(g.plan(true, now + Duration::from_millis(20)), Action::Idle, "resting pointer stays up without redrawing");
        assert!(g.shown, "resting pointer is still visible");
        assert_eq!(g.plan(false, now + Duration::from_millis(40)), Action::Hide);
        assert_eq!(g.plan(false, now + Duration::from_millis(60)), Action::Idle);
        assert!(matches!(g.plan(true, now + Duration::from_millis(80)), Action::Frame { reveal: true, .. }), "turning it back on shows it again");
    }

    #[test]
    fn gliding_redraws_until_it_arrives() {
        let mut g =
            Glide { from: (0.0, 0.0), to: (200.0, 100.0), start: Instant::now(), dur: Duration::from_millis(200), tap: None, shown: false, drawn: None };
        let t = Instant::now();
        assert!(matches!(g.plan(true, t), Action::Frame { reveal: true, .. }));
        assert!(matches!(g.plan(true, t + Duration::from_millis(50)), Action::Frame { reveal: false, .. }));
        assert!(matches!(g.plan(true, t + Duration::from_millis(250)), Action::Frame { reveal: false, .. }));
        assert_eq!(g.plan(true, t + Duration::from_millis(300)), Action::Idle, "settled pointer stops redrawing");
    }
}
