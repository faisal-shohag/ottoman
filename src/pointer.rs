//! Ottoman's own pointer: ONE rounded arrow in the brand teal, everywhere — desktop apps and over Chrome alike
//! (there is no second in-page cursor any more, so the user never sees two Ottoman arrows disagreeing). It
//! glides along a curved, hand-like path to each control Ottoman acts on and ripples when it clicks. The
//! user's own mouse is not moved by it.
//!
//! It is a small layered window on its own thread: click-through (WS_EX_TRANSPARENT, so `WindowFromPoint` sees
//! the app under it), never activated and visible in screen captures (aim checks look for it). It fades away
//! after a few idle seconds instead of parking on screen forever, and reappears on the next action; while an
//! approval is waiting or an aim check is capturing, it is held visible. Points are in the same screen
//! coordinates as `SetCursorPos` (the thread keeps the process's DPI awareness).

use std::{
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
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
            SW_SHOWNOACTIVATE, SetTimer, ShowWindow, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
        },
    },
    core::w,
};

use crate::motion::{self, Path};

pub use crate::motion::Speed;

/// Window size and where the arrow's tip sits in it (room around the tip for the click ripple).
const SIZE_PX: i32 = 72;
const TIP: f32 = 26.0;
/// Idle this long after the last action, the pointer starts fading; it is gone `FADE` later.
const IDLE_BEFORE_FADE: Duration = Duration::from_millis(3500);
const FADE: Duration = Duration::from_millis(800);

static ENABLED: AtomicBool = AtomicBool::new(false);
static SPEED: AtomicU8 = AtomicU8::new(1); // index into Speed::ALL; Balanced until config loads
static SEED: AtomicU64 = AtomicU64::new(1);

/// The current speed preset (Settings / panel quick switch). Read by the browser and input paths too, so one
/// setting paces every hand Ottoman has.
pub fn speed() -> Speed {
    Speed::ALL[(SPEED.load(Ordering::SeqCst) as usize).min(2)]
}

pub fn set_speed(s: Speed) {
    SPEED.store(Speed::ALL.iter().position(|x| *x == s).unwrap_or(1) as u8, Ordering::SeqCst);
}

struct Glide {
    path: Path,
    start: Instant,
    dur: Duration,
    tap: Option<Instant>,
    shown: bool,
    /// Held visible (approval waiting, aim capture): no idle fade.
    hold: bool,
    /// Last glide/tap, for the idle fade.
    active: Instant,
    /// Where the window was last drawn, ripple presence and alpha bucket, to skip redrawing a resting pointer.
    drawn: Option<(i32, i32, bool, u8)>,
}

/// What the pointer window should do on this tick.
#[derive(Debug, PartialEq)]
enum Action {
    Idle,
    Hide,
    Frame { pos: (f32, f32), ripple: Option<f32>, reveal: bool, alpha: f32 },
}

static GLIDE: LazyLock<Mutex<Glide>> = LazyLock::new(|| {
    let now = Instant::now();
    Mutex::new(Glide {
        path: motion::path((0.0, 0.0), (0.0, 0.0), 0, false),
        start: now,
        dur: Duration::ZERO,
        tap: None,
        shown: false,
        hold: false,
        active: now,
        drawn: None,
    })
});

impl Glide {
    fn at(&self, now: Instant) -> (f32, f32) {
        let t = if self.dur.is_zero() { 1.0 } else { (now.duration_since(self.start).as_secs_f32() / self.dur.as_secs_f32()).min(1.0) };
        self.path.at_eased(t)
    }

    /// Opacity now: full while acting or held, fading out after an idle spell, 0 once gone.
    fn alpha(&self, now: Instant) -> f32 {
        if self.hold || now < self.start + self.dur || self.tap.is_some_and(|t| now < t + Duration::from_millis(450)) {
            return 1.0;
        }
        let idle = now.duration_since(self.active);
        if idle <= IDLE_BEFORE_FADE {
            1.0
        } else if idle >= IDLE_BEFORE_FADE + FADE {
            0.0
        } else {
            1.0 - (idle - IDLE_BEFORE_FADE).as_secs_f32() / FADE.as_secs_f32()
        }
    }

    fn plan(&mut self, enabled: bool, now: Instant) -> Action {
        let alpha = if enabled { self.alpha(now) } else { 0.0 };
        if alpha <= 0.0 {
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
        let key = ((pos.0 - TIP).round() as i32, (pos.1 - TIP).round() as i32, ripple.is_some(), (alpha * 20.0) as u8);
        if self.shown && ripple.is_none() && alpha >= 1.0 && self.drawn == Some(key) {
            return Action::Idle;
        }
        let reveal = !self.shown;
        self.shown = true;
        self.drawn = Some(key);
        Action::Frame { pos, ripple, reveal, alpha }
    }
}

/// Shows or hides the pointer (Settings: "Ottoman's pointer").
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::SeqCst);
    if on {
        wake();
    }
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::SeqCst)
}

/// Where the pointer is headed (its target), for anchoring the approval card when the exact control is unknown.
pub fn target() -> (i32, i32) {
    let g = GLIDE.lock().unwrap();
    (g.path.to.0.round() as i32, g.path.to.1.round() as i32)
}

/// Keeps the pointer visible (approval waiting, aim-check capture) or lets it fade again.
pub fn hold(on: bool) {
    let mut g = GLIDE.lock().unwrap();
    g.hold = on;
    if on {
        g.active = Instant::now();
    }
}

/// Brings the pointer back at its current target without moving it.
pub fn wake() {
    let mut g = GLIDE.lock().unwrap();
    g.active = Instant::now();
}

/// Glides the pointer to screen point (x, y) along a curved path and returns how long until it arrives
/// (zero when the pointer is off). Callers overlap the wait with safety/model work; nobody has to block on it.
pub fn glide(x: i32, y: i32) -> Duration {
    glide_gentle(x, y, false)
}

/// Like [`glide`], but `gentle` paths never overshoot (dragging: the drop point matters).
pub fn glide_gentle(x: i32, y: i32, gentle: bool) -> Duration {
    if !ENABLED.load(Ordering::SeqCst) {
        return Duration::ZERO;
    }
    let now = Instant::now();
    let mut g = GLIDE.lock().unwrap();
    let to = (x as f32, y as f32);
    let from = g.at(now);
    let dist = (to.0 - from.0).hypot(to.1 - from.1);
    let dur = if dist < 1.0 { Duration::ZERO } else { motion::travel(dist, speed()) };
    let seed = SEED.fetch_add(1, Ordering::SeqCst);
    g.path = motion::path(from, to, seed, gentle);
    (g.start, g.dur, g.active) = (now, dur, now);
    dur
}

/// A click at the pointer's target: a ripple at the tip (and the pointer is awake for it).
pub fn tap() {
    if !ENABLED.load(Ordering::SeqCst) {
        return;
    }
    let mut g = GLIDE.lock().unwrap();
    let now = Instant::now();
    g.tap = Some(now);
    g.active = now;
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
        g.path = motion::path(rest, rest, 0, false);
        // Start faded out: the pointer first appears when Ottoman first acts, not parked on screen.
        g.active = Instant::now() - IDLE_BEFORE_FADE - FADE;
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
        // Stays visible in screenshots: Ottoman checks aim and results from screen captures.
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
            let Action::Frame { pos, ripple, reveal, alpha } = action else {
                let _ = ShowWindow(hwnd, SW_HIDE);
                return;
            };
            let px = std::slice::from_raw_parts_mut(bits, (SIZE_PX * SIZE_PX * 4) as usize);
            draw(px, SIZE_PX as usize, ripple, alpha);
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
fn draw(out: &mut [u8], size: usize, ripple: Option<f32>, alpha: f32) {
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
            out[i] = (c[2] * alpha * 255.0) as u8;
            out[i + 1] = (c[1] * alpha * 255.0) as u8;
            out[i + 2] = (c[0] * alpha * 255.0) as u8;
            out[i + 3] = (c[3] * alpha * 255.0) as u8;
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
        draw(&mut px, n, None, 1.0);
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
        draw(&mut px, n, Some(0.35), 1.0);
        let rgba: Vec<u8> = px.chunks(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
        let img = image::RgbaImage::from_raw(n as u32, n as u32, rgba).unwrap();
        image::imageops::resize(&img, n as u32 * 4, n as u32 * 4, image::imageops::FilterType::Nearest)
            .save(std::env::var("OTTOMAN_POINTER_PNG").unwrap())
            .unwrap();
    }

    fn glide_at(from: (f32, f32), to: (f32, f32), start: Instant, dur: Duration) -> Glide {
        Glide { path: motion::path(from, to, 7, false), start, dur, tap: None, shown: false, hold: false, active: start, drawn: None }
    }

    #[test]
    fn glides_curve_and_end_on_target() {
        let now = Instant::now();
        let g = glide_at((0.0, 0.0), (600.0, 0.0), now - Duration::from_secs(1), Duration::from_millis(300));
        assert_eq!(g.at(now), (600.0, 0.0));
        // Mid-glide the curved path is off the straight line.
        let mid = glide_at((0.0, 0.0), (600.0, 0.0), now, Duration::from_millis(300));
        assert!(mid.at(now + Duration::from_millis(150)).1.abs() > 4.0);
        assert!(motion::travel(10.0, Speed::Balanced) < motion::travel(800.0, Speed::Balanced));
    }

    #[test]
    fn fades_when_idle_and_reappears_on_action() {
        let rest = (1754.0, 874.0);
        let now = Instant::now();
        let mut g = glide_at(rest, rest, now, Duration::ZERO);
        assert!(matches!(g.plan(true, now), Action::Frame { reveal: true, alpha: 1.0, .. }), "awake pointer is shown");
        assert_eq!(g.plan(true, now + Duration::from_millis(20)), Action::Idle, "resting pointer does not redraw");
        // Fading: part-way through the fade it redraws with partial alpha, then hides.
        let fading = now + IDLE_BEFORE_FADE + Duration::from_millis(400);
        assert!(matches!(g.plan(true, fading), Action::Frame { alpha, .. } if alpha > 0.2 && alpha < 0.8), "fades out");
        assert_eq!(g.plan(true, now + IDLE_BEFORE_FADE + FADE + Duration::from_millis(50)), Action::Hide);
        assert_eq!(g.plan(true, now + IDLE_BEFORE_FADE + FADE + Duration::from_secs(5)), Action::Idle, "gone until the next action");
        // A new action wakes it.
        g.active = now + IDLE_BEFORE_FADE + FADE + Duration::from_secs(6);
        assert!(matches!(g.plan(true, g.active), Action::Frame { reveal: true, alpha: 1.0, .. }));
        // Disabled hides immediately; held never fades.
        assert_eq!(g.plan(false, g.active), Action::Hide);
        g.hold = true;
        assert!(matches!(g.plan(true, g.active + Duration::from_secs(60)), Action::Frame { alpha: 1.0, .. }), "held pointer stays");
    }

    #[test]
    fn gliding_redraws_until_it_arrives() {
        let t = Instant::now();
        let mut g = glide_at((0.0, 0.0), (200.0, 100.0), t, Duration::from_millis(200));
        assert!(matches!(g.plan(true, t), Action::Frame { reveal: true, .. }));
        assert!(matches!(g.plan(true, t + Duration::from_millis(50)), Action::Frame { reveal: false, .. }));
        assert!(matches!(g.plan(true, t + Duration::from_millis(250)), Action::Frame { reveal: false, .. }));
        assert_eq!(g.plan(true, t + Duration::from_millis(300)), Action::Idle, "settled pointer stops redrawing");
    }
}
