//! Ottoman's own pointer: ONE black arrow with a thin white rim and a soft shadow (Skydive-style), everywhere —
//! desktop apps and over Chrome alike (no second in-page cursor). It glides along a curved, hand-like path to
//! each control Ottoman acts on and ripples when it clicks; the arrow's tip is where the action lands. Over a
//! dark background it flips to a white arrow with a dark rim, so it never vanishes. The user's own mouse is not moved by it. Drawn with Direct2D (`d2d.rs`).
//!
//! It is a small layered window on its own thread: click-through (WS_EX_TRANSPARENT, so `WindowFromPoint` sees
//! the app under it), never activated and visible in screen captures (aim checks look for it). It fades away
//! after a few idle seconds instead of parking on screen forever, and reappears on the next action; while an
//! approval is waiting or an aim check is capturing, it is held visible. Points are in the same screen
//! coordinates as `SetCursorPos` (the thread keeps the process's DPI awareness).

use std::{
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        Graphics::Gdi::{GetDC, GetPixel, ReleaseDC},
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetSystemMetrics, MSG, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE,
            SW_SHOWNOACTIVATE, SetTimer, ShowWindow, TranslateMessage, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
            WS_EX_TRANSPARENT, WS_POPUP,
        },
    },
    core::w,
};

use crate::{
    d2d::{Canvas, Surface},
    motion::{self, Path},
};

pub use crate::motion::Speed;

/// Window size and where the arrow's tip sits in it (room around it for the click ripple), at 96 DPI.
const SIZE_PX: i32 = 72;
const TIP: f32 = 36.0;

/// The window's side and the tip's offset in it, in screen pixels at the display scale.
fn dims() -> (i32, f32) {
    let k = crate::d2d::scale();
    ((SIZE_PX as f32 * k).round() as i32, TIP * k)
}
/// Idle this long after the last action, the pointer starts fading; it is gone `FADE` later.
const IDLE_BEFORE_FADE: Duration = Duration::from_millis(3500);
const FADE: Duration = Duration::from_millis(800);

static ENABLED: AtomicBool = AtomicBool::new(false);
static SPEED: AtomicU8 = AtomicU8::new(1); // index into Speed::ALL; Balanced until config loads
static SEED: AtomicU64 = AtomicU64::new(1);
/// Where the pointer is born when it appears: the pill's bottom edge (i32::MIN: not set, start where it last was).
static HOME: (AtomicI32, AtomicI32) = (AtomicI32::new(i32::MIN), AtomicI32::new(i32::MIN));
/// Whether the screen around the tip is dark (the arrow then draws white with a dark rim).
static DARK_BG: AtomicBool = AtomicBool::new(false);
/// Sample the background every this many frames (~150 ms): screen reads are not free.
const SAMPLE_EVERY: u32 = 10;

/// Dark-background decision with hysteresis, so a mid-grey page does not make the arrow flicker.
fn pick_dark(was_dark: bool, luminance: f32) -> bool {
    if was_dark { luminance < 0.45 } else { luminance < 0.3 }
}

/// Mean relative luminance of four screen points around (x, y), `r` pixels out (clear of the arrow and its shadow).
fn background(x: f32, y: f32, r: f32) -> Option<f32> {
    // SAFETY: reading pixels through the screen DC, released before returning.
    unsafe {
        let dc = GetDC(None);
        let mut sum = 0.0;
        let mut n = 0;
        for (dx, dy) in [(r, 0.0), (-r, 0.0), (0.0, r), (0.0, -r)] {
            let c = GetPixel(dc, (x + dx).round() as i32, (y + dy).round() as i32).0;
            if c != u32::MAX {
                // COLORREF is 0x00BBGGRR.
                sum += crate::theme::luminance(((c & 0xFF) << 16) | (c & 0xFF00) | ((c >> 16) & 0xFF));
                n += 1;
            }
        }
        ReleaseDC(None, dc);
        (n > 0).then(|| sum / n as f32)
    }
}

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
        let tip = dims().1;
        let key = ((pos.0 - tip).round() as i32, (pos.1 - tip).round() as i32, ripple.is_some(), (alpha * 20.0) as u8);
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

/// Sets where the pointer is born when it appears (the pill's bottom centre, screen pixels).
pub fn set_home(x: i32, y: i32) {
    HOME.0.store(x, Ordering::Relaxed);
    HOME.1.store(y, Ordering::Relaxed);
}

/// The pointer's birthplace, if the pill has set one.
pub fn home() -> Option<(i32, i32)> {
    let (x, y) = (HOME.0.load(Ordering::Relaxed), HOME.1.load(Ordering::Relaxed));
    (x != i32::MIN).then_some((x, y))
}

/// Where Ottoman last acted, if the pointer glided or clicked within `within` (anchors reply bubbles).
pub fn recent(within: Duration) -> Option<(i32, i32)> {
    let g = GLIDE.lock().unwrap();
    (ENABLED.load(Ordering::SeqCst) && g.active.elapsed() < within).then(|| (g.path.to.0.round() as i32, g.path.to.1.round() as i32))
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
    // A hidden pointer does not jump from where it faded: it is born at the pill and flies out to the target.
    let from = match home() {
        Some(h) if g.alpha(now) <= 0.0 => (h.0 as f32, h.1 as f32),
        _ => g.at(now),
    };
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
    let (size, _) = dims();
    // SAFETY: window and timer creation on this thread, which pumps messages for them until the process ends.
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
            size,
            size,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| e.to_string())?;
        // Stays visible in screenshots: Ottoman checks aim and results from screen captures.
        let surface = Surface::new(size, size)?;
        CANVAS.with(|c| *c.borrow_mut() = Some((hwnd, surface)));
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
    static FRAMES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static CANVAS: std::cell::RefCell<Option<(HWND, Surface)>> = const { std::cell::RefCell::new(None) };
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
        let slot = c.borrow();
        let Some((hwnd, surface)) = slot.as_ref() else { return };
        let Action::Frame { pos, ripple, reveal, alpha } = action else {
            // SAFETY: our own window.
            let _ = unsafe { ShowWindow(*hwnd, SW_HIDE) };
            return;
        };
        let (size, tip) = dims();
        let k = crate::d2d::scale();
        let frame = FRAMES.with(|f| {
            f.set(f.get().wrapping_add(1));
            f.get()
        });
        if (reveal || frame.is_multiple_of(SAMPLE_EVERY))
            && let Some(lum) = background(pos.0, pos.1, 30.0 * k)
        {
            DARK_BG.store(pick_dark(DARK_BG.load(Ordering::Relaxed), lum), Ordering::Relaxed);
        }
        let dark = DARK_BG.load(Ordering::Relaxed);
        surface.draw((0, 0, size, size), |c| paint(c, (tip, tip), k, ripple, alpha, dark));
        surface.present(*hwnd, ((pos.0 - tip).round() as i32, (pos.1 - tip).round() as i32));
        if reveal {
            // SAFETY: our own window.
            let _ = unsafe { ShowWindow(*hwnd, SW_SHOWNOACTIVATE) };
        }
    });
}

/// How far below (and right of) the tip the arrow and its shadow reach, at 96 DPI: bubbles placed under the
/// tip start past it so they never cover the arrow.
pub const REACH: f32 = 32.0;

/// The arrow's outline (tip, right wing, notch, bottom wing) relative to the tip, at 96 DPI. The tip vertex sits
/// 1.5 px in, so the rounded rim's outer edge lands on the click point.
const ARROW: [(f32, f32); 4] = [(1.5, 1.5), (21.0, 8.8), (12.6, 12.6), (8.8, 21.0)];

/// One frame: a soft shadow, a white rim, the black arrow and, after a click, a ripple ring at the tip (white
/// under dark so it reads on light and dark pages alike). `at` is the tip; `k` is the display scale; `dark` (a
/// dark background) swaps the arrow to white with a dark rim.
fn paint(c: &Canvas, at: (f32, f32), k: f32, ripple: Option<f32>, alpha: f32, dark: bool) {
    let (rim, body) = if dark { (crate::theme::DOT, 0xFFFFFF) } else { (0xFFFFFF, crate::theme::DOT) };
    if let Some(age) = ripple {
        let r = (9.0 + 18.0 * (1.0 - (1.0 - age).powi(2))) * k;
        let fade = (1.0 - age) * alpha;
        c.stroke_ellipse(at, (r, r), 4.0 * k, 0xFFFFFF, 0.55 * fade);
        c.stroke_ellipse(at, (r, r), 2.0 * k, crate::theme::DOT, 0.85 * fade);
    }
    let arrow = |dx: f32, dy: f32| ARROW.map(|(x, y)| (at.0 + (x + dx) * k, at.1 + (y + dy) * k));
    // Soft shadow: widening strokes of a shape nudged down and right.
    let shadow = arrow(0.8, 2.0);
    for i in 0..4 {
        c.stroke_polygon(&shadow, (6.0 + 2.5 * i as f32) * k, 0x000000, 0.06 * alpha);
    }
    let shape = arrow(0.0, 0.0);
    c.stroke_polygon(&shape, 6.0 * k, rim, alpha);
    c.fill_polygon(&shape, body, alpha);
    // Rounds the body's corners (round joins) the way the rim rounds its own.
    c.stroke_polygon(&shape, 2.4 * k, body, alpha);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered_on(ripple: Option<f32>, dark: bool) -> Surface {
        let s = Surface::new(SIZE_PX, SIZE_PX).unwrap();
        s.draw((0, 0, SIZE_PX, SIZE_PX), |c| paint(c, (TIP, TIP), 1.0, ripple, 1.0, dark));
        s
    }

    fn rendered(ripple: Option<f32>) -> Surface {
        rendered_on(ripple, false)
    }

    /// BGRA of the pixel at (dx, dy) from the tip.
    fn px_at(s: &Surface, dx: f32, dy: f32) -> [u8; 4] {
        let i = (((TIP + dy) as usize) * SIZE_PX as usize + (TIP + dx) as usize) * 4;
        s.pixels()[i..i + 4].try_into().unwrap()
    }

    /// Inside the body; on the rim outside the top edge.
    const BODY: (f32, f32) = (8.0, 8.0);
    const RIM: (f32, f32) = (12.0, 3.0);

    #[test]
    fn flips_to_a_white_arrow_on_dark_backgrounds_with_hysteresis() {
        let s = rendered_on(None, true);
        assert!(px_at(&s, BODY.0, BODY.1).iter().all(|c| *c > 240), "white body on dark");
        assert!(px_at(&s, RIM.0, RIM.1)[..3].iter().all(|c| *c < 40), "dark rim on dark");
        assert!(pick_dark(false, 0.1) && !pick_dark(false, 0.35), "light until clearly dark");
        assert!(pick_dark(true, 0.4) && !pick_dark(true, 0.5), "stays dark through mid-grey");
    }

    #[test]
    fn draws_a_black_arrow_with_a_white_rim_tip_on_the_click_point() {
        let s = rendered(None);
        let px = s.pixels();
        let body = px_at(&s, BODY.0, BODY.1);
        assert_eq!(body[3], 255);
        assert!(body[..3].iter().all(|c| *c < 40), "black body {body:?}");
        assert!(px_at(&s, RIM.0, RIM.1).iter().all(|c| *c > 220), "white rim {:?}", px_at(&s, RIM.0, RIM.1));
        // The tip is the arrow's extreme point: the click point is covered, nothing reaches up-left of it.
        assert!(px_at(&s, 0.0, 0.0)[3] > 200, "tip on the click point {:?}", px_at(&s, 0.0, 0.0));
        assert!(px_at(&s, -3.0, -3.0)[3] < 10, "nothing past the tip {:?}", px_at(&s, -3.0, -3.0));
        // The arrow points up-left: down-left and up-right of the tip stay clear.
        assert_eq!(px_at(&s, -12.0, 20.0)[3], 0, "clear beside the arrow");
        assert_eq!(px_at(&s, 20.0, -10.0)[3], 0, "clear above the wing");
        assert_eq!(px[3], 0, "clear corner");
        assert!(px.chunks(4).all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]), "premultiplied");
        let with_ripple = rendered(Some(0.4));
        assert!(with_ripple.pixels().chunks(4).filter(|p| p[3] > 0).count() > px.chunks(4).filter(|p| p[3] > 0).count(), "ripple adds a ring");
    }

    /// Writes the pointer (with a ripple) to the PNG path in OTTOMAN_POINTER_PNG, for a look.
    #[test]
    #[ignore]
    fn preview() {
        let s = rendered(Some(0.35));
        let n = SIZE_PX as u32;
        let rgba: Vec<u8> = s.pixels().chunks(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
        let img = image::RgbaImage::from_raw(n, n, rgba).unwrap();
        image::imageops::resize(&img, n * 4, n * 4, image::imageops::FilterType::Nearest).save(std::env::var("OTTOMAN_POINTER_PNG").unwrap()).unwrap();
    }

    /// A small app scene (a heading, a "Save" and a "Delete" button) on a light or dark page with the pointer at
    /// `at`, as JPEG (what aim checks send). Buttons: Save centred at (240, 230), Delete at (560, 230).
    fn scene(dark: bool, at: (f32, f32)) -> Vec<u8> {
        use crate::d2d::{DWRITE_FONT_WEIGHT_REGULAR, DWRITE_FONT_WEIGHT_SEMI_BOLD, text};
        let (w, h) = (800, 420);
        let (page, ink, button) = if dark { (0x1E1F22, 0xE8E8E8, 0x3A3D42) } else { (0xF7F7F8, 0x1A1A1A, 0xE4E6EA) };
        let s = Surface::new(w, h).unwrap();
        s.draw((0, 0, w, h), |c| {
            c.fill_round_rect((0.0, 0.0, w as f32, h as f32), 0.0, page, 1.0);
            let title = text("Unsaved changes in report.docx", 26.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, 700.0).unwrap();
            c.text(&title, (80.0, 90.0), title.units(), ink, 1.0);
            for (cx, label, fill) in [(240.0, "Save", 0x2563EB), (560.0, "Delete", button)] {
                c.fill_round_rect((cx - 90.0, 200.0, 180.0, 60.0), 10.0, fill, 1.0);
                let t = text(label, 22.0, DWRITE_FONT_WEIGHT_REGULAR, 160.0).unwrap();
                c.text(&t, (cx - t.w / 2.0, 230.0 - t.h / 2.0), t.units(), if fill == 0x2563EB { 0xFFFFFF } else { ink }, 1.0);
            }
            paint(c, at, 1.0, None, 1.0, dark);
        });
        let rgb: Vec<u8> = s.pixels().chunks(4).flat_map(|p| [p[2], p[1], p[0]]).collect();
        let img = image::RgbImage::from_raw(w as u32, h as u32, rgb).unwrap();
        if let Ok(dir) = std::env::var("OTTOMAN_POINTER_DIR") {
            let _ = img.save(format!("{dir}/scene-{}-{}-{}.png", if dark { "dark" } else { "light" }, at.0, at.1));
        }
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80).encode_image(&img).unwrap();
        out
    }

    /// Aim checks still find the pointer: the real decision model judges the pointer on "Save" (yes), on "Delete"
    /// and on blank page (no), on light and dark pages, three runs each. Prints every probability.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "calls Gemini (needs GEMINI_API_KEY or the stored key); run with --ignored"]
    async fn aim_check_finds_the_pointer() {
        let _ = dotenvy::dotenv();
        let d = crate::decider::Decider::new(crate::config::api_key().expect("Gemini key"), crate::config::Config::default().decision_model);
        // Save spans x 150-330, y 200-260. The last two judge the tip, not the body: the tip just outside Save
        // with the arrow's body over its corner (no), and the tip inside Save's corner with the body off it (yes).
        let cases = [
            ((240.0, 230.0), true, "on Save"),
            ((560.0, 230.0), false, "on Delete"),
            ((400.0, 340.0), false, "on blank page"),
            ((138.0, 186.0), false, "tip outside Save, body over it"),
            ((322.0, 252.0), true, "tip in Save's corner, body off it"),
        ];
        let mut wrong = Vec::new();
        for dark in [false, true] {
            for &(at, want, name) in &cases {
                let frame = scene(dark, at);
                for run in 0..3 {
                    // No coordinates: the model has to find the pointer in the picture.
                    let p = d.aimed("Save the report", "Click \"Save\"", "wherever the pointer is drawn on the screenshot", Some(&frame)).await.unwrap_or(-1.0);
                    println!("aim {} {name} run {run}: p={p:.2}", if dark { "dark" } else { "light" });
                    if (p >= 0.5) != want {
                        wrong.push(format!("{} {name} run {run}: {p:.2}", if dark { "dark" } else { "light" }));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "wrong aim verdicts: {wrong:?}");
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
