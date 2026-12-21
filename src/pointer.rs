//! Ottoman's own pointer: ONE teal arrow with a white rim and a soft shadow (Skydive-style), everywhere —
//! desktop apps and over Chrome alike (no second in-page cursor). It glides along a curved, hand-like path to
//! each control Ottoman acts on and ripples when it clicks; the arrow's tip is where the action lands. The white rim
//! keeps it visible on any background. The user's own mouse is not moved by it. Drawn with Direct2D (`d2d.rs`).
//!
//! It is a small layered window on its own thread: click-through (WS_EX_TRANSPARENT, so `WindowFromPoint` sees
//! the app under it), never activated and visible in screen captures (aim checks look for it). It is always on screen while
//! enabled: at rest it stays where Ottoman last acted. Points are in the same screen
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

static ENABLED: AtomicBool = AtomicBool::new(false);
static SPEED: AtomicU8 = AtomicU8::new(1); // index into Speed::ALL; Balanced until config loads
static SEED: AtomicU64 = AtomicU64::new(1);
/// Where the pointer is born when it appears: the pill's bottom edge (i32::MIN: not set, start where it last was).
static HOME: (AtomicI32, AtomicI32) = (AtomicI32::new(i32::MIN), AtomicI32::new(i32::MIN));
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
    /// Last glide/tap (anchors reply bubbles near recent work).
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
        active: now,
        drawn: None,
    })
});

impl Glide {
    fn at(&self, now: Instant) -> (f32, f32) {
        let t = if self.dur.is_zero() { 1.0 } else { (now.duration_since(self.start).as_secs_f32() / self.dur.as_secs_f32()).min(1.0) };
        self.path.at_eased(t)
    }

    fn plan(&mut self, enabled: bool, now: Instant) -> Action {
        let alpha = if enabled { 1.0 } else { 0.0 };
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
        if self.shown && ripple.is_none() && self.drawn == Some(key) {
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
        surface.draw((0, 0, size, size), |c| paint(c, (tip, tip), k, ripple, alpha));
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

/// One frame: a soft shadow, a white rim, the teal arrow and, after a click, a teal ripple ring at the tip.
/// `at` is the tip; `k` is the display scale.
fn paint(c: &Canvas, at: (f32, f32), k: f32, ripple: Option<f32>, alpha: f32) {
    let (rim, body) = (0xFFFFFF, crate::theme::TEAL);
    if let Some(age) = ripple {
        let r = (9.0 + 18.0 * (1.0 - (1.0 - age).powi(2))) * k;
        let fade = (1.0 - age) * alpha;
        c.stroke_ellipse(at, (r, r), 4.0 * k, 0xFFFFFF, 0.55 * fade);
        c.stroke_ellipse(at, (r, r), 2.0 * k, body, 0.85 * fade);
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

/// A small app scene (a heading, a "Save" and a "Delete" button) on a light or dark page with the pointer at
/// `at`, as JPEG (what aim checks send). Buttons: Save centred at (240, 230), Delete at (560, 230).
pub fn aim_scene(dark: bool, at: (f32, f32)) -> Vec<u8> {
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
        paint(c, at, 1.0, None, 1.0);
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

/// One aim-check case: what the scene shows, whether the pointer is on "Save", and the decision model's answer
/// (-1 on an error, which never counts as right).
#[derive(Clone, Debug)]
pub struct AimCase {
    pub name: String,
    pub want: bool,
    pub p: f64,
}

impl AimCase {
    pub fn right(&self) -> bool {
        self.p >= 0.0 && (self.p >= 0.5) == self.want
    }
}

/// The fixed aim-check suite (Phase 1's scenes, also run by the benchmark): 5 pointer positions on a light and a
/// dark page, `runs` times each. Save spans x 150-330, y 200-260. The last two judge the tip, not the body: the
/// tip just outside Save with the arrow's body over its corner (no), and the tip inside Save's corner with the
/// body off it (yes). No coordinates are given: the model has to find the pointer in the picture.
pub async fn aim_suite(d: &crate::decider::Decider, runs: usize) -> Vec<AimCase> {
    let cases = [
        ((240.0, 230.0), true, "on Save"),
        ((560.0, 230.0), false, "on Delete"),
        ((400.0, 340.0), false, "on blank page"),
        ((138.0, 186.0), false, "tip outside Save, body over it"),
        ((322.0, 252.0), true, "tip in Save's corner, body off it"),
    ];
    let mut out = Vec::new();
    for dark in [false, true] {
        for &(at, want, name) in &cases {
            let frame = aim_scene(dark, at);
            for run in 0..runs {
                let p =
                    d.aimed("Save the report", "Click \"Save\"", "wherever the pointer is drawn on the screenshot", Some(&frame)).await.unwrap_or_else(|e| {
                        eprintln!("aim check error: {e}");
                        -1.0
                    });
                out.push(AimCase { name: format!("{} {name} run {run}", if dark { "dark" } else { "light" }), want, p });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered(ripple: Option<f32>) -> Surface {
        let s = Surface::new(SIZE_PX, SIZE_PX).unwrap();
        s.draw((0, 0, SIZE_PX, SIZE_PX), |c| paint(c, (TIP, TIP), 1.0, ripple, 1.0));
        s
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
    fn draws_a_teal_arrow_with_a_white_rim_tip_on_the_click_point() {
        let s = rendered(None);
        let px = s.pixels();
        let body = px_at(&s, BODY.0, BODY.1);
        assert_eq!(body[3], 255);
        // BGRA of theme::TEAL (0x14B8A6).
        assert!(body[0].abs_diff(0xA6) < 8 && body[1].abs_diff(0xB8) < 8 && body[2].abs_diff(0x14) < 8, "teal body {body:?}");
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

    /// Aim checks still find the pointer: the real decision model judges the pointer on "Save" (yes), on "Delete"
    /// and on blank page (no), on light and dark pages, three runs each. Prints every probability.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "calls Gemini (needs GEMINI_API_KEY or the stored key); run with --ignored"]
    async fn aim_check_finds_the_pointer() {
        let _ = dotenvy::dotenv();
        let d = crate::decider::Decider::new(crate::config::api_key().expect("Gemini key"), crate::config::Config::default().decision_model);
        let results = aim_suite(&d, 3).await;
        for r in &results {
            println!("aim {}: p={:.2}", r.name, r.p);
        }
        let wrong: Vec<String> = results.iter().filter(|r| !r.right()).map(|r| format!("{}: {:.2}", r.name, r.p)).collect();
        assert!(wrong.is_empty(), "wrong aim verdicts: {wrong:?}");
    }

    fn glide_at(from: (f32, f32), to: (f32, f32), start: Instant, dur: Duration) -> Glide {
        Glide { path: motion::path(from, to, 7, false), start, dur, tap: None, shown: false, active: start, drawn: None }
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
    fn stays_on_screen_at_rest() {
        let rest = (1754.0, 874.0);
        let now = Instant::now();
        let mut g = glide_at(rest, rest, now, Duration::ZERO);
        assert!(matches!(g.plan(true, now), Action::Frame { reveal: true, alpha: 1.0, .. }), "shown");
        assert_eq!(g.plan(true, now + Duration::from_millis(20)), Action::Idle, "resting pointer does not redraw");
        assert_eq!(g.plan(true, now + Duration::from_secs(600)), Action::Idle, "still shown long after the last action, never hidden");
        assert!(g.shown);
        assert_eq!(g.plan(false, now + Duration::from_secs(600)), Action::Hide, "only the setting hides it");
        assert!(matches!(g.plan(true, now + Duration::from_secs(601)), Action::Frame { reveal: true, .. }), "back when switched on");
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
