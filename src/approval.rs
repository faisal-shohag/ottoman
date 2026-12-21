//! The approval bubble: one compact near-white row at the target the action will land on — a tier dot, the
//! exact action in full (never shortened: it is what the user approves), an icon-only Cancel (×) and Allow,
//! and a hairline countdown. Running out of time means no; hovering the bubble pauses
//! the countdown. Clicks count only from the user's real mouse (injected input — including Ottoman's own —
//! is ignored) and only after the bubble has been up for a moment, so a click meant for the page cannot land
//! on it. It never takes focus, so no key typed elsewhere answers it.
//!
//! Presentation only: answers go through `PanelEvent::Answer` to the same `Approvals::resolve` as voice and
//! the tray, grants stay exact-action, and if the bubble cannot show, the pill/tray/voice still work. There is
//! no auto-approve. Excluded from screen capture, so the model never reads its own question.

use std::{
    cell::RefCell,
    sync::mpsc,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::{ReleaseCapture, SetCapture},
            Input::{GetCurrentInputMessageSource, IMO_INJECTED, INPUT_MESSAGE_SOURCE},
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, GetCursorPos, GetSystemMetrics, GetWindowRect, HTCLIENT, IDC_ARROW, IDC_HAND, IsWindow, KillTimer,
                LoadCursorW, MA_NOACTIVATE, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOWNOACTIVATE, SetCursor, SetTimer,
                SetWindowDisplayAffinity, ShowWindow, WDA_EXCLUDEFROMCAPTURE, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_SETCURSOR, WM_TIMER,
                WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
    core::w,
};

use crate::{
    d2d::{self, Canvas, Surface, Text},
    panel::PanelEvent,
    safety::{ApprovalPrompt, Tier},
    theme::{AMBER, DOT, PAPER, QUIET},
};

/// Unanswered this long (not counting time hovered) means no.
const TIMEOUT: f32 = 30.0;
/// Clicks are ignored this long after the bubble appears: it can pop up under a cursor mid-click.
const ARM: Duration = Duration::from_millis(500);
/// Sizes at 96 DPI: padding, corner radius, the action text's widest line, buttons, and the shadow margin.
const PAD: f32 = 12.0;
const RADIUS: f32 = 14.0;
const TEXT_W: f32 = 320.0;
const TEXT_PX: f32 = 14.0;
const DOT_W: f32 = 14.0;
const BTN_H: f32 = 30.0;
const ALLOW_W: f32 = 66.0;
const GAP: f32 = 8.0;
const MARGIN: f32 = 16.0;
const TICK_MS: u32 = 16;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Hit {
    Allow,
    Cancel,
}

/// Where things are, in window pixels (the bubble sits `MARGIN` in from the window's corner).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Layout {
    k: f32,
    /// Bubble rectangle (x, y, w, h).
    bubble: (f32, f32, f32, f32),
    cancel: (f32, f32, f32, f32),
    allow: (f32, f32, f32, f32),
}

impl Layout {
    /// The layout for an action text `text` (w, h) pixels at scale `k`: one row, as wide as the text needs, the
    /// buttons centred on the right.
    fn new(k: f32, text: (f32, f32)) -> Layout {
        let (m, pad, btn) = (MARGIN * k, PAD * k, BTN_H * k);
        let w = pad + DOT_W * k + text.0 + GAP * 1.5 * k + btn + GAP * 0.75 * k + ALLOW_W * k + pad;
        let h = text.1.max(btn) + 2.0 * pad;
        let y = m + (h - btn) / 2.0;
        let allow = (m + w - pad - ALLOW_W * k, y, ALLOW_W * k, btn);
        let cancel = (allow.0 - GAP * 0.75 * k - btn, y, btn, btn);
        Layout { k, bubble: (m, m, w, h), cancel, allow }
    }

    /// Window size: the bubble plus its shadow margin on every side.
    fn window(&self) -> (i32, i32) {
        let m = MARGIN * self.k;
        ((self.bubble.2 + 2.0 * m).ceil() as i32, (self.bubble.3 + 2.0 * m).ceil() as i32)
    }

    fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        let inside = |r: (f32, f32, f32, f32)| x >= r.0 && x <= r.0 + r.2 && y >= r.1 && y <= r.1 + r.3;
        if inside(self.allow) {
            Some(Hit::Allow)
        } else if inside(self.cancel) {
            Some(Hit::Cancel)
        } else {
            None
        }
    }

    fn over(&self, x: f32, y: f32) -> bool {
        let b = self.bubble;
        x >= b.0 && x <= b.0 + b.2 && y >= b.1 && y <= b.1 + b.3
    }
}

/// The window's top-left for a bubble of `size` (bubble pixels) about `anchor`: centred below the target, past
/// the pointer's arrow, so the arrow and the reply bubble above it stay visible; flipped above near the bottom,
/// kept on the screen.
fn place(anchor: (i32, i32), size: (f32, f32), margin: f32, screen: (i32, i32)) -> (i32, i32) {
    let (sw, sh) = (screen.0 as f32, screen.1 as f32);
    let gap = crate::pointer::REACH * d2d::scale();
    let mut top = anchor.1 as f32 + gap;
    if top + size.1 > sh - 8.0 {
        top = anchor.1 as f32 - gap - size.1;
    }
    let left = (anchor.0 as f32 - size.0 / 2.0).clamp(8.0, (sw - size.0 - 8.0).max(8.0));
    let top = top.clamp(8.0, (sh - size.1 - 8.0).max(8.0));
    ((left - margin).round() as i32, (top - margin).round() as i32)
}

/// Seconds left after `dt` more seconds; the clock stands still while `paused` (the user is reading).
fn tick(remaining: f32, dt: f32, paused: bool) -> f32 {
    if paused { remaining } else { (remaining - dt).max(0.0) }
}

struct State {
    hwnd: HWND,
    events: Option<mpsc::Sender<PanelEvent>>,
    shown: Option<Instant>,
    last: Instant,
    remaining: f32,
    summary: Option<Text>,
    irreversible: bool,
    layout: Layout,
    at: (i32, i32),
    surface: Option<Surface>,
    press: Option<Hit>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok().and_then(|mut s| s.as_mut().map(f)))
}

fn window() -> Option<HWND> {
    if let Some(h) = with(|s| s.hwnd)
        // SAFETY: plain query.
        && unsafe { IsWindow(Some(h)) }.as_bool()
    {
        return Some(h);
    }
    // SAFETY: Win32 window creation on the UI thread; the window lives for the process.
    let hwnd = unsafe {
        let instance = GetModuleHandleW(None).ok()?;
        let class = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: instance.into(), lpszClassName: w!("OttomanApproval"), ..Default::default() };
        RegisterClassW(&class);
        // No title: it stays out of the window list the model sees.
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("OttomanApproval"),
            w!(""),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| tracing::warn!("approval bubble: {e}"))
        .ok()?;
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        hwnd
    };
    let k = d2d::scale();
    STATE.with(|s| {
        *s.borrow_mut() = Some(State {
            hwnd,
            events: None,
            shown: None,
            last: Instant::now(),
            remaining: TIMEOUT,
            summary: None,
            irreversible: false,
            layout: Layout::new(k, (TEXT_W * k, TEXT_PX * 1.4 * k)),
            at: (0, 0),
            surface: None,
            press: None,
        })
    });
    Some(hwnd)
}

/// Shows the bubble for an approval prompt at its target (UI thread). Falls back silently to the pill, tray
/// and voice if it cannot show — never auto-approves.
pub fn show(prompt: &ApprovalPrompt, events: &mpsc::Sender<PanelEvent>) {
    let Some(hwnd) = window() else { return };
    let k = d2d::scale();
    let summary = d2d::text(&prompt.summary, TEXT_PX * k, d2d::DWRITE_FONT_WEIGHT_MEDIUM, TEXT_W * k);
    let layout = Layout::new(k, summary.as_ref().map_or((TEXT_W * k, TEXT_PX * 1.4 * k), |t| (t.w.ceil(), t.h)));
    let anchor = prompt.anchor.unwrap_or_else(crate::pointer::target);
    // SAFETY: plain metric queries.
    let screen = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let at = place(anchor, (layout.bubble.2, layout.bubble.3), MARGIN * k, screen);
    with(|s| {
        s.events = Some(events.clone());
        s.shown = Some(Instant::now());
        s.last = Instant::now();
        s.remaining = TIMEOUT;
        s.summary = summary;
        s.irreversible = prompt.tier == Tier::Irreversible;
        s.layout = layout;
        s.at = at;
        s.press = None;
    });
    render();
    // SAFETY: our own window.
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(Some(hwnd), 1, TICK_MS, None);
    }
}

/// Hides the bubble (UI thread); a later answer from it is impossible until the next `show`.
pub fn hide() {
    if let Some(hwnd) = with(|s| {
        s.shown = None;
        s.press = None;
        s.hwnd
    }) {
        // SAFETY: our own window.
        unsafe {
            let _ = KillTimer(Some(hwnd), 1);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

fn answer(ok: bool) {
    if let Some(Some(tx)) = with(|s| s.shown.is_some().then(|| s.events.clone()).flatten()) {
        let _ = tx.send(PanelEvent::Answer(ok));
    }
    hide();
}

/// Whether the message being handled came from injected input (SendInput, including Ottoman's own hands).
fn injected() -> bool {
    let mut src = INPUT_MESSAGE_SOURCE::default();
    // SAFETY: fills our struct for the message being processed.
    unsafe { GetCurrentInputMessageSource(&mut src) }.is_ok() && src.originId == IMO_INJECTED
}

/// The cursor in window pixels.
fn cursor(hwnd: HWND) -> (f32, f32) {
    let (mut c, mut r) = (POINT::default(), RECT::default());
    // SAFETY: plain queries on our own window.
    unsafe {
        let _ = GetCursorPos(&mut c);
        let _ = GetWindowRect(hwnd, &mut r);
    }
    ((c.x - r.left) as f32, (c.y - r.top) as f32)
}

fn armed(s: &State) -> bool {
    s.shown.is_some_and(|t| t.elapsed() >= ARM)
}

extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let at = || ((l.0 & 0xFFFF) as i16 as f32, ((l.0 >> 16) & 0xFFFF) as i16 as f32);
    match msg {
        WM_TIMER => {
            render();
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR if (l.0 & 0xFFFF) as u32 == HTCLIENT => {
            let (x, y) = cursor(hwnd);
            let button = with(|s| s.layout.hit(x, y).is_some()).unwrap_or(false);
            // SAFETY: loads a shared system cursor.
            unsafe {
                if let Ok(c) = LoadCursorW(None, if button { IDC_HAND } else { IDC_ARROW }) {
                    SetCursor(Some(c));
                }
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            let real = !injected();
            let (x, y) = at();
            with(|s| s.press = if real && armed(s) { s.layout.hit(x, y) } else { None });
            // SAFETY: mouse capture on our own window.
            unsafe { SetCapture(hwnd) };
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            // SAFETY: ends our own mouse capture.
            let _ = unsafe { ReleaseCapture() };
            let real = !injected();
            let (x, y) = at();
            let hit = with(|s| s.press.take().filter(|p| real && armed(s) && s.layout.hit(x, y) == Some(*p))).flatten();
            if let Some(h) = hit {
                answer(h == Hit::Allow);
            }
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

/// Advances the countdown and pushes a new frame; running out answers no.
fn render() {
    let expired = with(|s| {
        if s.shown.is_none() {
            return false;
        }
        let now = Instant::now();
        let dt = now.duration_since(s.last).as_secs_f32().min(0.1);
        s.last = now;
        let (x, y) = cursor(s.hwnd);
        let hover = s.layout.over(x, y);
        s.remaining = tick(s.remaining, dt, hover || s.press.is_some());
        if s.remaining <= 0.0 {
            return true;
        }
        let (w, h) = s.layout.window();
        if s.surface.as_ref().is_none_or(|c| c.w != w || c.h != h) {
            s.surface = Surface::new(w, h).map_err(|e| tracing::warn!("approval surface: {e}")).ok();
        }
        let Some(surface) = s.surface.as_ref() else { return false };
        let frame = Frame {
            layout: s.layout,
            irreversible: s.irreversible,
            summary: s.summary.as_ref(),
            left: s.remaining / TIMEOUT,
            hover: if hover { s.layout.hit(x, y) } else { None },
            armed: armed(s),
        };
        surface.draw((0, 0, w, h), |c| frame.paint(c));
        surface.present(s.hwnd, s.at);
        false
    })
    .unwrap_or(false);
    if expired {
        tracing::info!("approval timed out: declined");
        answer(false);
    }
}

struct Frame<'a> {
    layout: Layout,
    irreversible: bool,
    summary: Option<&'a Text>,
    /// Fraction of the countdown left, 1 .. 0.
    left: f32,
    hover: Option<Hit>,
    armed: bool,
}

impl Frame<'_> {
    fn paint(&self, c: &Canvas) {
        let l = self.layout;
        let k = l.k;
        let (bx, by, bw, bh) = l.bubble;
        let r = RADIUS * k;
        for i in 1..=4 {
            let g = i as f32 * 2.0 * k;
            c.fill_round_rect((bx - g / 2.0, by + g * 0.7, bw + g, bh + g / 2.0), r + g, 0x000000, 0.05);
        }
        c.fill_round_rect(l.bubble, r, PAPER, 0.98);
        c.stroke_round_rect((bx + 0.5, by + 0.5, bw - 1.0, bh - 1.0), r, 1.0, 0x000000, 0.08);

        // Tier dot: amber for irreversible actions (send, pay, delete), quiet grey otherwise.
        // It sits on the first line of the action, so a wrapped action still reads from the dot.
        let line = TEXT_PX * 1.25 * k;
        let (text_y, text_h) = self.summary.map_or((by + (bh - line) / 2.0, line), |t| (by + (bh - t.h) / 2.0, t.h));
        let dot_y = text_y + text_h.min(line) / 2.0;
        c.fill_circle((bx + PAD * k + 3.5 * k, dot_y), 3.5 * k, if self.irreversible { AMBER } else { QUIET }, 1.0);
        if let Some(t) = self.summary {
            c.text(t, (bx + (PAD + DOT_W) * k, text_y), t.units(), DOT, 1.0);
        }

        // Buttons look disabled until they can take a click.
        let a = if self.armed { 1.0 } else { 0.5 };
        let hot = |h: Hit| self.armed && self.hover == Some(h);
        let (cx, cy, cw, ch) = l.cancel;
        let centre = (cx + cw / 2.0, cy + ch / 2.0);
        c.fill_circle(centre, cw / 2.0, if hot(Hit::Cancel) { 0xD1D5DB } else { 0xE5E7EB }, a);
        let arm = 4.5 * k;
        c.line((centre.0 - arm, centre.1 - arm), (centre.0 + arm, centre.1 + arm), 1.6 * k, DOT, a);
        c.line((centre.0 - arm, centre.1 + arm), (centre.0 + arm, centre.1 - arm), 1.6 * k, DOT, a);
        let r = l.allow;
        c.fill_round_rect(r, r.3 / 2.0, if hot(Hit::Allow) { 0x3A3A3A } else { DOT }, a);
        if let Some(t) = d2d::text("Allow", 13.5 * k, d2d::DWRITE_FONT_WEIGHT_SEMI_BOLD, r.2) {
            c.text(&t, (r.0 + (r.2 - t.w) / 2.0, r.1 + (r.3 - t.h) / 2.0), t.units(), 0xFFFFFF, a);
        }

        // Countdown: a hairline along the bottom edge that empties toward "no".
        let inset = RADIUS * k;
        c.fill_round_rect((bx + inset, by + bh - 3.0 * k, (bw - 2.0 * inset) * self.left.clamp(0.0, 1.0), 1.5 * k), 0.75 * k, DOT, 0.25);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sits_below_the_target_flips_above_near_the_bottom_and_stays_on_screen() {
        let screen = (1920, 1080);
        let size = (360.0, 150.0);
        let (x, y) = place((960, 400), size, 16.0, screen);
        assert!(y + 16 >= 400 + crate::pointer::REACH as i32, "below the target, clear of the arrow");
        assert_eq!(x + 16 + 180, 960, "centred");
        let (_, y) = place((960, 1000), size, 16.0, screen);
        assert!(y + 16 + 150 < 1000, "flipped above near the bottom");
        let (x, _) = place((5, 400), size, 16.0, screen);
        assert_eq!(x + 16, 8, "kept on screen");
    }

    #[test]
    fn countdown_runs_out_to_no_and_pauses_while_hovered() {
        assert_eq!(tick(10.0, 0.5, true), 10.0);
        assert_eq!(tick(10.0, 0.5, false), 9.5);
        assert_eq!(tick(0.2, 0.5, false), 0.0);
    }

    #[test]
    fn buttons_route_and_paint() {
        let l = Layout::new(1.0, (200.0, 36.0));
        let centre = |r: (f32, f32, f32, f32)| (r.0 + r.2 / 2.0, r.1 + r.3 / 2.0);
        let (ax, ay) = centre(l.allow);
        let (cx, cy) = centre(l.cancel);
        assert_eq!(l.hit(ax, ay), Some(Hit::Allow));
        assert_eq!(l.hit(cx, cy), Some(Hit::Cancel));
        assert_eq!(l.hit(l.bubble.0 + 20.0, l.bubble.1 + 20.0), None);
        assert!(l.cancel.0 + l.cancel.2 < l.allow.0, "Cancel left of Allow");

        let (w, h) = l.window();
        let s = Surface::new(w, h).unwrap();
        let summary = d2d::text("Send the email to Dana", TEXT_PX, d2d::DWRITE_FONT_WEIGHT_MEDIUM, TEXT_W);
        let f = Frame { layout: l, irreversible: true, summary: summary.as_ref(), left: 1.0, hover: None, armed: true };
        s.draw((0, 0, w, h), |c| f.paint(c));
        let px = |x: f32, y: f32| -> [u8; 4] { s.pixels()[((y as usize) * w as usize + x as usize) * 4..][..4].try_into().unwrap() };
        assert!(px(l.allow.0 + 6.0, ay)[..3].iter().all(|c| *c < 40), "dark Allow");
        assert!(px(l.cancel.0 + 6.0, cy)[0] > 200, "light Cancel");
        assert!(px(cx + 2.0, cy + 2.0)[..3].iter().all(|c| *c < 120), "dark \u{d7} on Cancel");
        assert!(l.bubble.3 < 70.0, "one compact row");
        assert_eq!(px(1.0, 1.0)[3], 0, "clear corner lets clicks through");
        assert!(s.pixels().chunks(4).all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]), "premultiplied");
    }

    /// Writes the bubble to the PNG path in OTTOMAN_APPROVAL_PNG, for a look (OTTOMAN_APPROVAL_TEXT sets the action).
    #[test]
    #[ignore]
    fn preview() {
        let text = std::env::var("OTTOMAN_APPROVAL_TEXT").unwrap_or_else(|_| "Send the email \u{201c}Q3 numbers\u{201d} to Dana Smith".into());
        let summary = d2d::text(&text, TEXT_PX, d2d::DWRITE_FONT_WEIGHT_MEDIUM, TEXT_W);
        let l = Layout::new(1.0, summary.as_ref().map_or((TEXT_W, 20.0), |t| (t.w.ceil(), t.h)));
        let (w, h) = l.window();
        let s = Surface::new(w, h).unwrap();
        let f = Frame { layout: l, irreversible: true, summary: summary.as_ref(), left: 0.8, hover: Some(Hit::Allow), armed: true };
        s.draw((0, 0, w, h), |c| f.paint(c));
        let rgba: Vec<u8> = s.pixels().chunks(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
        let img = image::RgbaImage::from_raw(w as u32, h as u32, rgba).unwrap();
        let mut bg = image::RgbaImage::from_pixel(w as u32, h as u32, image::Rgba([120, 170, 230, 255]));
        image::imageops::overlay(&mut bg, &img, 0, 0);
        image::imageops::resize(&bg, w as u32 * 2, h as u32 * 2, image::imageops::FilterType::Triangle)
            .save(std::env::var("OTTOMAN_APPROVAL_PNG").unwrap())
            .unwrap();
    }
}
