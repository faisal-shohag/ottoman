//! The pill: Ottoman's one control surface, Skydive-style. A light frosted capsule at the top centre of the
//! screen (drag it anywhere). Idle it shrinks to a small round mic button; hovering, listening or working
//! widens it to show what Ottoman is doing — a state dot, the current step or state word and a short caption —
//! with the mic on the right and, while Ottoman is busy, a black Stop button beside it.
//!
//! Click the mic to start or stop talking, the text to type instead (or double-click, or Ctrl+Shift+T),
//! Stop (or right-click) to stop everything. Ottoman's pointer is born at the pill's bottom edge
//! ([`crate::pointer::set_home`]) and idle replies hang just below it. States come from real session/tool state,
//! never decoration; progress is a real step count, never a fake percentage.
//!
//! A layered window drawn with Direct2D/DirectWrite (`d2d.rs`), never takes focus, excluded from screen
//! captures so the model's screenshots never show it. Transparent pixels let clicks through.

use std::{cell::RefCell, sync::mpsc, time::Instant};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{ReleaseCapture, SetCapture},
            WindowsAndMessaging::{
                CS_DBLCLKS, CreateWindowExW, DefWindowProcW, GetCursorPos, GetSystemMetrics, GetWindowRect, HTCLIENT, IDC_ARROW, IDC_HAND, LoadCursorW,
                MA_NOACTIVATE, RegisterClassW, SM_CXSCREEN, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetCursor, SetTimer,
                SetWindowDisplayAffinity, SetWindowPos, ShowWindow, WDA_EXCLUDEFROMCAPTURE, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE,
                WM_MOUSEMOVE, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
    core::w,
};

use crate::{
    audio::Audio,
    d2d::{self, Canvas, Surface, Text},
    theme::{DOT, PAPER},
};

/// What the user did with the pill.
#[derive(Debug, PartialEq)]
pub enum OrbEvent {
    /// Click the orb: start or stop talking.
    Click,
    /// Right-click: stop everything.
    Stop,
    /// Dropped after a drag, at this top-left corner (screen pixels).
    Moved(i32, i32),
    /// Double-click, or click the pill: open the text input.
    TextInput,
}

/// What Ottoman is actually doing, for the pill's word, colour and motion. Driven by session/tool state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OrbState {
    #[default]
    Idle,
    Listening,
    Thinking,
    Working,
    /// Waiting on a page or app (load, settle, wait_for).
    Waiting,
    Verifying,
    /// The user grabbed mouse/keyboard; Ottoman is hands-off until they let go.
    PausedByYou,
    NeedsOk,
    Error,
    Speaking,
}

impl OrbState {
    pub fn label(self) -> Option<&'static str> {
        Some(match self {
            OrbState::Idle => return None,
            OrbState::Listening => "Listening",
            OrbState::Thinking => "Thinking",
            OrbState::Working => "Working",
            OrbState::Waiting => "Waiting",
            OrbState::Verifying => "Verifying",
            OrbState::PausedByYou => "Paused by you",
            OrbState::NeedsOk => "Needs your OK",
            OrbState::Error => "Something went wrong",
            OrbState::Speaking => "Speaking",
        })
    }

    fn color(self) -> u32 {
        self.colors().0
    }

    /// The state dot's colour (first), plus a second tone and pace kept for the state's motion.
    fn colors(self) -> (u32, u32, f32) {
        match self {
            OrbState::NeedsOk => (crate::theme::AMBER, 0xFB923C, 0.5),
            OrbState::Error => (crate::theme::RED, 0xFB7185, 0.3),
            OrbState::PausedByYou => (0x94A3B8, 0x64748B, 0.05),
            OrbState::Thinking => (0x38BDF8, 0x818CF8, 0.7),
            OrbState::Waiting => (0x818CF8, 0xA78BFA, 0.35),
            OrbState::Verifying => (0x2DD4BF, 0x4ADE80, 0.45),
            OrbState::Listening => (crate::theme::TEAL, 0x22D3EE, 0.25),
            OrbState::Speaking => (crate::theme::TEAL_BRIGHT, 0x38BDF8, 0.35),
            OrbState::Working => (crate::theme::TEAL, 0x38BDF8, 0.55),
            OrbState::Idle => (crate::theme::TEAL_DARK, 0x155E75, 0.08),
        }
    }

    /// The state a running tool puts the orb in.
    pub fn for_tool(name: &str) -> OrbState {
        match name {
            "wait_for" | "navigate" | "open_app" | "new_tab" => OrbState::Waiting,
            "verify_action" => OrbState::Verifying,
            "confirm_action" => OrbState::NeedsOk,
            _ => OrbState::Working,
        }
    }

    pub fn busy(self) -> bool {
        matches!(self, OrbState::Thinking | OrbState::Working | OrbState::Waiting | OrbState::Verifying | OrbState::PausedByYou | OrbState::NeedsOk)
    }

    /// Priority: an approval or error always wins; paused-by-you beats the work it interrupted; speaking
    /// beats listening but not real work.
    pub fn derive(approval: bool, error: bool, paused: bool, activity: OrbState, speaking: bool, mic: bool) -> OrbState {
        if approval {
            OrbState::NeedsOk
        } else if error {
            OrbState::Error
        } else if paused && activity.busy() {
            OrbState::PausedByYou
        } else if activity.busy() || activity == OrbState::Thinking {
            activity
        } else if speaking {
            OrbState::Speaking
        } else if mic {
            OrbState::Listening
        } else {
            OrbState::Idle
        }
    }
}

/// Friendly current-step words for the pill, from the tool that just started.
pub fn step_label(tool: &str) -> &'static str {
    match tool {
        "observe_workspace" => "Looking at the screen",
        "click_element" | "app_click" | "click_at" => "Clicking",
        "type_text" | "app_type" => "Typing",
        "navigate" | "new_tab" | "go_back" => "Opening the page",
        "open_app" => "Opening the app",
        "verify_action" => "Checking it worked",
        "run_steps" => "Working through the steps",
        "wait_for" => "Waiting for the page",
        "confirm_action" => "Waiting for your OK",
        "annotate" => "Showing you",
        "scroll" => "Scrolling",
        "press_key" | "app_press" => "Pressing keys",
        "read_page" | "inspect_element" | "search_workspace" => "Reading",
        "remember" => "Remembering that",
        "calculate" => "Working it out",
        _ => "Working",
    }
}

/// What the pill shows, besides the live loudness.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Look {
    pub mic: bool,
    pub working: bool,
    pub approval: bool,
    /// Session/tool activity (Thinking/Working/Waiting/Verifying/…), from UiEvent::State.
    pub activity: OrbState,
    /// The user is holding mouse/keyboard right now (takeover), polled by the UI thread.
    pub paused: bool,
    /// An error happened recently; the pill says so briefly, then falls back.
    pub error_until: Option<Instant>,
    /// Progress: finished steps (counted, never shown: they hold raw typed text) and the current one.
    pub done: Vec<String>,
    pub current: Option<String>,
    /// Latest caption (spoken words, last step, approval summary) and when it changed.
    pub caption: String,
    pub caption_at: Option<Instant>,
}

impl Look {
    pub fn caption(&mut self, text: &str) {
        let t: String = crate::overlay::clean_reply(text).split_whitespace().collect::<Vec<_>>().join(" ");
        if t != self.caption {
            self.caption = t;
            self.caption_at = Some(Instant::now());
        }
    }

    pub fn state(&self, speaking: bool) -> OrbState {
        let error = self.error_until.is_some_and(|t| Instant::now() < t);
        let activity = if self.working && !self.activity.busy() { OrbState::Working } else { self.activity };
        OrbState::derive(self.approval, error, self.paused, activity, speaking, self.mic)
    }

    /// The bare state word (tests; the pill uses `pill_text`).
    #[cfg(test)]
    fn label(&self, speaking: bool) -> Option<&'static str> {
        self.state(speaking).label()
    }

    /// The pill's two parts: a short lead in the state colour, and the detail after it. While a step runs the
    /// lead is that step ("Typing") and the detail its real number; a fresh caption (spoken words, approval
    /// summary) replaces the detail. The lead is never repeated in the detail.
    fn pill_text(&self, speaking: bool, fresh: bool) -> Option<(String, String)> {
        let state = self.state(speaking);
        let caption = if fresh || state == OrbState::NeedsOk { self.caption.as_str() } else { "" };
        let (lead, detail) = match (&self.current, state) {
            (Some(step), OrbState::Working | OrbState::Waiting | OrbState::Verifying) => {
                (step.clone(), if caption.is_empty() { format!("step {}", self.done.len() + 1) } else { caption.to_string() })
            }
            _ => (state.label().unwrap_or(if caption.is_empty() { "" } else { "Ottoman" }).to_string(), caption.to_string()),
        };
        if lead.is_empty() {
            return None;
        }
        let detail = detail.strip_prefix(lead.as_str()).map(|d| d.trim_start_matches([' ', ':', '—', '-', '.']).to_string()).unwrap_or(detail);
        Some((lead, detail))
    }
}

/// The window at 96 DPI: room for the widest pill and its shadow (transparent pixels let clicks through).
const WIN_W: f32 = 520.0;
const WIN_H: f32 = 76.0;
/// The pill's top edge, height, and its narrowest (idle, a round mic button) and widest sizes, at 96 DPI.
const PILL_TOP: f32 = 10.0;
const PILL_H: f32 = 44.0;
const MIN_W: f32 = PILL_H;
const MAX_W: f32 = 500.0;
/// Round buttons (mic, Stop): diameter, and the gap between them.
const BTN: f32 = 32.0;
const GAP: f32 = 6.0;
/// Text: size, left padding (before the state dot), and the placeholder shown on hover.
const TEXT_PX: f32 = 15.0;
const PAD: f32 = 18.0;
const PLACEHOLDER: &str = "Ask Ottoman";
const MUTED: u32 = 0x6B7280;
/// A caption fades out after this long without news, unless Ottoman is busy.
const CAPTION_SECS: f32 = 8.0;
const TICK_MS: u32 = 16;
/// Pixels the pointer must move before a press becomes a drag instead of a click.
const DRAG_SLOP: i32 = 4;

/// Where things are in the window this frame, at 96 DPI (for drawing and click routing).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Layout {
    /// Pill left edge and width.
    x: f32,
    w: f32,
    mic: (f32, f32),
    stop: Option<(f32, f32)>,
}

/// What a click at (x, y) in the window (96 DPI) lands on.
#[derive(Debug, PartialEq)]
enum Hit {
    Mic,
    Stop,
    Text,
    Nothing,
}

impl Layout {
    /// A pill `w` wide, centred in the window, with Stop shown when `busy`. Buttons sit at the right end.
    fn new(w: f32, busy: bool) -> Layout {
        let x = (WIN_W - w) / 2.0;
        let cy = PILL_TOP + PILL_H / 2.0;
        let mic = (x + w - PILL_H / 2.0, cy);
        // Stop only fits once the pill has opened past the mic button.
        let stop = (busy && w >= MIN_W + BTN + GAP).then_some((mic.0 - BTN - GAP, cy));
        Layout { x, w, mic, stop }
    }

    fn hit(&self, x: f32, y: f32) -> Hit {
        let near = |c: (f32, f32)| (x - c.0).hypot(y - c.1) <= BTN / 2.0 + 3.0;
        if y < PILL_TOP || y > PILL_TOP + PILL_H || x < self.x || x > self.x + self.w {
            Hit::Nothing
        } else if near(self.mic) {
            Hit::Mic
        } else if self.stop.is_some_and(near) {
            Hit::Stop
        } else if self.w > MIN_W + 1.0 {
            Hit::Text
        } else {
            Hit::Mic
        }
    }

    /// Room for text: from after the state dot to just before the first button.
    fn text_room(&self) -> f32 {
        self.stop.unwrap_or(self.mic).0 - BTN / 2.0 - GAP - (self.x + PAD + 14.0)
    }
}

/// The width a pill needs for text `text_w` wide (None: idle, the round button), within the min/max.
fn pill_width(text_w: Option<f32>, busy: bool) -> f32 {
    match text_w {
        None => MIN_W,
        Some(t) => (PAD + 14.0 + t + GAP + PILL_H + if busy { BTN + GAP } else { 0.0 }).clamp(220.0, MAX_W),
    }
}

/// Lays `text` out on one line in at most `room` pixels, cutting it with an ellipsis when it does not fit.
fn fit(text: &str, px: f32, weight: windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT, room: f32) -> Option<Text> {
    let t = d2d::text(text, px, weight, 100_000.0)?;
    if t.w <= room || text.is_empty() {
        return Some(t);
    }
    let chars: Vec<char> = text.chars().collect();
    let mut keep = ((chars.len() as f32 * room / t.w) as usize).min(chars.len());
    loop {
        let cut = chars[..keep].iter().collect::<String>().trim_end().to_string() + "\u{2026}";
        let t = d2d::text(&cut, px, weight, 100_000.0)?;
        if t.w <= room || keep == 0 {
            return Some(t);
        }
        keep -= 1;
    }
}

struct State {
    hwnd: HWND,
    audio: Audio,
    look: Look,
    events: mpsc::Sender<OrbEvent>,
    last: Instant,
    start: Instant,
    /// Smoothed loudness, so the mic ring swells instead of flickering.
    level: f32,
    press: Option<Press>,
    surface: Option<Surface>,
    /// Current (eased) pill width at 96 DPI, and this frame's layout.
    width: f32,
    layout: Layout,
    /// Last shown pill text, kept while the pill closes.
    shown: Option<(String, String)>,
    /// Signature of the last presented frame; identical frames are not redrawn or presented,
    /// so an idle pill costs no 60 fps wakeups.
    presented: Option<FrameKey>,
}

/// Everything that can change the pill's pixels, quantised so sub-pixel animation steps that
/// would draw identically do not count as changes.
#[derive(PartialEq)]
struct FrameKey {
    state: OrbState,
    mic: bool,
    level: u8,
    width: i32,
    open: u8,
    pulse: u8,
    text: Option<(String, String)>,
    pos: (i32, i32),
    k: u32,
}

#[allow(clippy::too_many_arguments)]
fn frame_key(state: OrbState, mic: bool, level: f32, width: f32, open: f32, t: f32, text: Option<&(String, String)>, pos: (i32, i32), k: f32) -> FrameKey {
    let pulsing = open > 0.0 && matches!(state, OrbState::Thinking | OrbState::Listening);
    FrameKey {
        state,
        mic,
        level: if mic { (level.clamp(0.0, 1.0) * 24.0) as u8 } else { 0 },
        width: width.round() as i32,
        open: (open.clamp(0.0, 1.0) * 32.0) as u8,
        pulse: if pulsing { ((t * 4.0).sin().abs() * 16.0) as u8 } else { 0 },
        text: text.cloned(),
        pos,
        k: k.to_bits(),
    }
}

struct Press {
    cursor: POINT,
    window: POINT,
    dragging: bool,
    /// Where the press landed, in window pixels at 96 DPI.
    at: (f32, f32),
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn scale_of(hwnd: HWND) -> f32 {
    // SAFETY: GetDpiForWindow on our own window.
    unsafe { GetDpiForWindow(hwnd) }.max(96) as f32 / 96.0
}

/// Creates and shows the pill on the calling (UI) thread, which must run a message loop. `at` is the saved
/// top-left corner; when missing or off every screen the pill starts at the top centre.
pub fn show(audio: Audio, at: Option<(i32, i32)>, events: mpsc::Sender<OrbEvent>) -> Result<(), String> {
    // SAFETY: Win32 window creation on this thread; every handle is checked and the window lives for the process.
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = WNDCLASSW { style: CS_DBLCLKS, lpfnWndProc: Some(proc), hInstance: instance.into(), lpszClassName: w!("OttomanOrb"), ..Default::default() };
        RegisterClassW(&class);
        // No title: it stays out of the window list the model sees.
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("OttomanOrb"),
            w!(""),
            WS_POPUP,
            0,
            0,
            WIN_W as i32,
            WIN_H as i32,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("Could not create the pill: {e}"))?;
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        let k = scale_of(hwnd);
        let (w, h) = ((WIN_W * k).round() as i32, (WIN_H * k).round() as i32);
        let (x, y) = match at {
            Some((x, y)) if !MonitorFromPoint(POINT { x: x + w / 2, y: y + h / 2 }, MONITOR_DEFAULTTONULL).is_invalid() => (x, y),
            _ => ((GetSystemMetrics(SM_CXSCREEN) - w) / 2, 0),
        };
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        let now = Instant::now();
        STATE.with(|s| {
            *s.borrow_mut() = Some(State {
                hwnd,
                audio,
                look: Look::default(),
                events,
                last: now,
                start: now,
                level: 0.0,
                press: None,
                surface: None,
                width: MIN_W,
                layout: Layout::new(MIN_W, false),
                shown: None,
                presented: None,
            })
        });
        render();
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(Some(hwnd), 1, TICK_MS, None);
    }
    Ok(())
}

/// Updates what the pill shows (call on the UI thread).
pub fn set(f: impl FnOnce(&mut Look)) {
    STATE.with(|s| {
        if let Ok(mut s) = s.try_borrow_mut()
            && let Some(s) = s.as_mut()
        {
            f(&mut s.look);
        }
    });
}

/// The cursor in the window at 96 DPI, plus the raw cursor point and the window rectangle.
fn cursor_in(hwnd: HWND) -> ((f32, f32), POINT, RECT) {
    let (mut c, mut r) = (POINT::default(), RECT::default());
    // SAFETY: plain queries on our own window.
    unsafe {
        let _ = GetCursorPos(&mut c);
        let _ = GetWindowRect(hwnd, &mut r);
    }
    let k = scale_of(hwnd);
    (((c.x - r.left) as f32 / k, (c.y - r.top) as f32 / k), c, r)
}

extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => {
            render();
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR if (l.0 & 0xFFFF) as u32 == HTCLIENT => {
            let (at, _, _) = cursor_in(hwnd);
            let button = STATE.with(|s| s.try_borrow().ok().and_then(|s| s.as_ref().map(|s| matches!(s.layout.hit(at.0, at.1), Hit::Mic | Hit::Stop))));
            // SAFETY: loads a shared system cursor.
            unsafe {
                if let Ok(c) = LoadCursorW(None, if button.unwrap_or(false) { IDC_HAND } else { IDC_ARROW }) {
                    SetCursor(Some(c));
                }
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            let (at, cursor, r) = cursor_in(hwnd);
            // SAFETY: mouse capture on our own window.
            unsafe { SetCapture(hwnd) };
            with(|s| s.press = Some(Press { cursor, window: POINT { x: r.left, y: r.top }, dragging: false, at }));
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            with(|s| {
                let Some(p) = s.press.as_mut() else { return };
                let (_, c, _) = cursor_in(s.hwnd);
                let (dx, dy) = (c.x - p.cursor.x, c.y - p.cursor.y);
                if !p.dragging && dx.abs().max(dy.abs()) > DRAG_SLOP {
                    p.dragging = true;
                }
                if p.dragging {
                    // SAFETY: moves our own window.
                    unsafe {
                        let _ = SetWindowPos(s.hwnd, None, p.window.x + dx, p.window.y + dy, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                    }
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            // SAFETY: ends our own mouse capture.
            let _ = unsafe { ReleaseCapture() };
            with(|s| {
                let Some(p) = s.press.take() else { return };
                let event = if p.dragging {
                    let (_, _, r) = cursor_in(s.hwnd);
                    Some(OrbEvent::Moved(r.left, r.top))
                } else {
                    match s.layout.hit(p.at.0, p.at.1) {
                        Hit::Mic => Some(OrbEvent::Click),
                        Hit::Stop => Some(OrbEvent::Stop),
                        Hit::Text => Some(OrbEvent::TextInput),
                        Hit::Nothing => None,
                    }
                };
                if let Some(e) = event {
                    let _ = s.events.send(e);
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            with(|s| drop(s.events.send(OrbEvent::TextInput)));
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            with(|s| drop(s.events.send(OrbEvent::Stop)));
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

fn with(f: impl FnOnce(&mut State)) {
    STATE.with(|s| {
        if let Ok(mut s) = s.try_borrow_mut()
            && let Some(s) = s.as_mut()
        {
            f(s);
        }
    });
}

/// Width of the pill's text (lead, a gap, detail) at 96 DPI.
fn text_width(text: &(String, String), k: f32) -> f32 {
    let w = |t: &str, weight| if t.is_empty() { 0.0 } else { d2d::text(t, TEXT_PX * k, weight, 100_000.0).map_or(0.0, |t| t.w) };
    let gap = if text.0.is_empty() || text.1.is_empty() { 0.0 } else { 6.0 * k };
    (w(&text.0, d2d::DWRITE_FONT_WEIGHT_SEMI_BOLD) + gap + w(&text.1, d2d::DWRITE_FONT_WEIGHT_REGULAR)) / k
}

/// Advances the animation and pushes a new frame to the window.
fn render() {
    with(|s| {
        let now = Instant::now();
        let dt = now.duration_since(s.last).as_secs_f32().min(0.1);
        s.last = now;
        let (mic, speaker) = s.audio.levels();
        let speaking = speaker > 0.01;
        let target = if s.look.mic { mic } else { 0.0 };
        // Fast attack, slow release.
        let ease = if target > s.level { 1.0 - (-dt * 30.0).exp() } else { 1.0 - (-dt * 6.0).exp() };
        s.level += (target - s.level) * ease;

        let k = scale_of(s.hwnd);
        let (at, _, r) = cursor_in(s.hwnd);
        let hover = s.press.is_none() && s.layout.hit(at.0, at.1) != Hit::Nothing;
        let fresh = s.look.caption_at.is_some_and(|t| now.duration_since(t).as_secs_f32() < CAPTION_SECS);
        let text = s.look.pill_text(speaking, fresh).or_else(|| hover.then(|| (String::new(), PLACEHOLDER.to_string())));
        let state = s.look.state(speaking);
        let busy = state.busy() || speaking;
        if text.is_some() {
            s.shown = text.clone();
        }
        let want = pill_width(text.as_ref().map(|t| text_width(t, k)), busy);
        s.width += (want - s.width) * (1.0 - (-dt * 14.0).exp());
        if (want - s.width).abs() < 0.5 {
            s.width = want;
        }
        s.layout = Layout::new(s.width, busy);
        // Ottoman's pointer is born at the pill's bottom edge.
        crate::pointer::set_home(r.left + ((s.layout.x + s.layout.w / 2.0) * k) as i32, r.top + ((PILL_TOP + PILL_H) * k) as i32);

        let (w, h) = ((WIN_W * k).round() as i32, (WIN_H * k).round() as i32);
        if s.surface.as_ref().is_none_or(|c| c.w != w || c.h != h) {
            s.surface = Surface::new(w, h).map_err(|e| tracing::warn!("pill surface: {e}")).ok();
        }
        let open = ((s.width - MIN_W) / 60.0).clamp(0.0, 1.0);
        let key = frame_key(
            state,
            s.look.mic,
            s.level,
            s.width,
            open,
            now.duration_since(s.start).as_secs_f32(),
            s.shown.as_ref().filter(|_| open > 0.0),
            (r.left, r.top),
            k,
        );
        if s.presented.as_ref() == Some(&key) {
            return;
        }
        s.presented = Some(key);
        let Some(surface) = s.surface.as_ref() else { return };
        let frame = Frame {
            k,
            t: now.duration_since(s.start).as_secs_f32(),
            layout: s.layout,
            state,
            mic: s.look.mic,
            level: s.level,
            open,
            text: s.shown.as_ref().filter(|_| open > 0.0),
        };
        surface.draw((0, 0, w, h), |c| frame.paint(c));
        surface.present(s.hwnd, (r.left, r.top));
    });
}

/// One frame of the pill.
struct Frame<'a> {
    k: f32,
    t: f32,
    layout: Layout,
    state: OrbState,
    mic: bool,
    level: f32,
    /// 0 closed (round button) .. 1 fully open: text and Stop fade with it.
    open: f32,
    text: Option<&'a (String, String)>,
}

impl Frame<'_> {
    fn paint(&self, c: &Canvas) {
        let k = self.k;
        let l = self.layout;
        let rect = (l.x * k, PILL_TOP * k, l.w * k, PILL_H * k);
        let radius = PILL_H * k / 2.0;
        // Soft shadow, frosted paper, hairline.
        for i in 1..=4 {
            let g = i as f32 * 1.6 * k;
            c.fill_round_rect((rect.0 - g / 2.0, rect.1 + g * 0.8, rect.2 + g, rect.3 + g / 2.0), radius + g, 0x000000, 0.045);
        }
        c.fill_round_rect(rect, radius, PAPER, 0.94);
        c.stroke_round_rect((rect.0 + 0.5, rect.1 + 0.5, rect.2 - 1.0, rect.3 - 1.0), radius, 1.0, 0x000000, 0.08);

        let cy = (PILL_TOP + PILL_H / 2.0) * k;
        if let Some((lead, detail)) = self.text {
            let a = self.open;
            let mut x = (l.x + PAD) * k;
            // State dot; it breathes while Ottoman is thinking or listening.
            if self.state != OrbState::Idle {
                let pulse = if matches!(self.state, OrbState::Thinking | OrbState::Listening) { 0.65 + 0.35 * (self.t * 4.0).sin().abs() } else { 1.0 };
                c.fill_circle((x + 4.0 * k, cy), 4.0 * k, self.state.color(), a * pulse);
            }
            x += 14.0 * k;
            let mut room = l.text_room() * k;
            if !lead.is_empty()
                && let Some(t) = fit(lead, TEXT_PX * k, d2d::DWRITE_FONT_WEIGHT_SEMI_BOLD, room)
            {
                c.text(&t, (x, cy - t.h / 2.0), t.units(), DOT, a);
                x += t.w + 6.0 * k;
                room -= t.w + 6.0 * k;
            }
            if !detail.is_empty()
                && room > 20.0 * k
                && let Some(t) = fit(detail, TEXT_PX * k, d2d::DWRITE_FONT_WEIGHT_REGULAR, room)
            {
                c.text(&t, (x, cy - t.h / 2.0), t.units(), if lead.is_empty() { MUTED } else { 0x374151 }, a);
            }
        }
        let r = BTN / 2.0 * k;
        // Mic: dark and filled while listening, with a ring that follows your voice.
        let m = (l.mic.0 * k, l.mic.1 * k);
        if self.mic {
            let ring = r - (1.5 + 3.0 * (1.0 - self.level)) * k;
            c.fill_circle(m, r, DOT, 1.0);
            c.stroke_ellipse(m, (ring, ring), 1.5 * k, 0xFFFFFF, 0.15 + 0.45 * self.level);
        }
        mic_glyph(c, m, k, if self.mic { 0xFFFFFF } else { DOT });
        // Stop: a black circle with a white rounded square, only while Ottoman is busy.
        if let Some(s) = l.stop {
            let s = (s.0 * k, s.1 * k);
            let a = self.open;
            c.fill_circle(s, r, DOT, a);
            let q = 5.0 * k;
            c.fill_round_rect((s.0 - q, s.1 - q, 2.0 * q, 2.0 * q), 2.0 * k, 0xFFFFFF, a);
        }
    }
}

/// A small microphone: capsule head, cup, stem and base.
fn mic_glyph(c: &Canvas, at: (f32, f32), k: f32, hex: u32) {
    let p = |x: f32, y: f32| (at.0 + x * k, at.1 + y * k);
    let w = 1.6 * k;
    c.fill_round_rect((at.0 - 3.5 * k, at.1 - 8.0 * k, 7.0 * k, 11.0 * k), 3.5 * k, hex, 1.0);
    for (a, b) in [
        ((-6.0, -1.0), (-6.0, 0.5)),
        ((6.0, -1.0), (6.0, 0.5)),
        ((-6.0, 0.5), (0.0, 5.0)),
        ((6.0, 0.5), (0.0, 5.0)),
        ((0.0, 5.0), (0.0, 8.0)),
        ((-3.5, 8.0), (3.5, 8.0)),
    ] {
        c.line(p(a.0, a.1), p(b.0, b.1), w, hex, 1.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw(frame: &Frame) -> Surface {
        let s = Surface::new(WIN_W as i32, WIN_H as i32).unwrap();
        s.draw((0, 0, WIN_W as i32, WIN_H as i32), |c| frame.paint(c));
        s
    }

    fn pixel(s: &Surface, x: f32, y: f32) -> [u8; 4] {
        let i = ((y as usize) * WIN_W as usize + x as usize) * 4;
        s.pixels()[i..i + 4].try_into().unwrap()
    }

    fn frame(layout: Layout, text: Option<&(String, String)>) -> Frame<'_> {
        Frame { k: 1.0, t: 0.3, layout, state: OrbState::Working, mic: false, level: 0.0, open: if text.is_some() { 1.0 } else { 0.0 }, text }
    }

    #[test]
    fn idle_is_a_round_mic_button_with_clear_surroundings() {
        let l = Layout::new(MIN_W, false);
        let s = draw(&frame(l, None));
        let cy = PILL_TOP + PILL_H / 2.0;
        assert!(pixel(&s, WIN_W / 2.0 - PILL_H / 2.0 + 4.0, cy)[3] > 200, "paper inside the button");
        assert_eq!(pixel(&s, 2.0, 2.0)[3], 0, "clear corner");
        assert_eq!(pixel(&s, WIN_W / 2.0 - 60.0, cy)[3], 0, "nothing beside the closed pill");
        assert!(s.pixels().chunks(4).all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]), "premultiplied");
        assert_eq!(l.hit(WIN_W / 2.0, cy), Hit::Mic, "the closed pill is the mic button");
        assert_eq!(l.hit(WIN_W / 2.0, 2.0), Hit::Nothing);
    }

    #[test]
    fn open_pill_shows_text_mic_and_stop_and_routes_clicks() {
        let text = ("Clicking".to_string(), "step 2".to_string());
        let l = Layout::new(pill_width(Some(120.0), true), true);
        assert!(l.w > 220.0 && l.stop.is_some());
        let s = draw(&frame(l, Some(&text)));
        let stop = l.stop.unwrap();
        let ring = pixel(&s, stop.0 - 10.0, stop.1);
        assert!(ring[3] > 240 && ring[..3].iter().all(|c| *c < 40), "black Stop button {ring:?}");
        assert!(pixel(&s, stop.0, stop.1)[..3].iter().all(|c| *c > 220), "white square inside Stop");
        let cy = PILL_TOP + PILL_H / 2.0;
        let dark = (0..20).flat_map(|dy| ((l.x + PAD + 14.0) as usize..(l.x + PAD + 120.0) as usize).map(move |x| (x as f32, cy - 10.0 + dy as f32)));
        assert!(dark.map(|(x, y)| pixel(&s, x, y)).any(|p| p[0] < 80 && p[3] > 200), "dark step text drawn");
        assert_eq!(l.hit(l.mic.0, l.mic.1), Hit::Mic);
        assert_eq!(l.hit(stop.0, stop.1), Hit::Stop);
        assert_eq!(l.hit(l.x + PAD + 30.0, cy), Hit::Text);
        assert!(l.text_room() > 60.0);
    }

    #[test]
    fn width_follows_text_within_bounds() {
        assert_eq!(pill_width(None, false), MIN_W);
        assert_eq!(pill_width(Some(10.0), false), 220.0, "short text still gets a comfortable pill");
        assert!(pill_width(Some(200.0), true) > pill_width(Some(200.0), false), "Stop takes room");
        assert_eq!(pill_width(Some(5000.0), true), MAX_W);
        let cut = fit(&"word ".repeat(100), 15.0, d2d::DWRITE_FONT_WEIGHT_REGULAR, 200.0).unwrap();
        assert!(cut.w <= 200.0, "ellipsis keeps text inside: {}", cut.w);
    }

    #[test]
    fn pill_states_and_captions() {
        let mut l = Look { mic: true, ..Default::default() };
        assert_eq!(l.label(false), Some("Listening"));
        assert_eq!(l.label(true), Some("Speaking"));
        l.working = true;
        assert_eq!(l.label(false), Some("Working"));
        l.approval = true;
        assert_eq!(l.label(true), Some("Needs your OK"));
        assert_eq!(Look::default().label(false), None);
        l.caption("  Clicked\n \"Send\" ");
        assert_eq!(l.caption, "Clicked \"Send\"");
    }

    #[test]
    fn states_derive_by_priority_and_tools_map() {
        use OrbState::*;
        assert_eq!(OrbState::derive(true, true, true, Working, true, true), NeedsOk);
        assert_eq!(OrbState::derive(false, true, true, Working, false, true), Error);
        assert_eq!(OrbState::derive(false, false, true, Working, false, true), PausedByYou);
        assert_eq!(OrbState::derive(false, false, true, Idle, false, true), Listening);
        assert_eq!(OrbState::derive(false, false, false, Thinking, true, true), Thinking);
        assert_eq!(OrbState::derive(false, false, false, Idle, true, true), Speaking);
        assert_eq!(OrbState::derive(false, false, false, Idle, false, false), Idle);
        assert_eq!(OrbState::for_tool("wait_for"), Waiting);
        assert_eq!(OrbState::for_tool("verify_action"), Verifying);
        assert_eq!(OrbState::for_tool("click_element"), Working);
        let mut l = Look { activity: Waiting, ..Default::default() };
        assert_eq!(l.label(false), Some("Waiting"));
        l.done = vec!["type #26 \"1234567812345678\" text".into()];
        l.current = Some("Checking it worked".into());
        // The current step leads with its real number; finished steps (raw typed text) are never shown.
        assert_eq!(l.pill_text(false, false), Some(("Checking it worked".into(), "step 2".into())));
        // A fresh caption replaces the step number.
        l.caption("Looks right");
        assert_eq!(l.pill_text(false, true), Some(("Checking it worked".into(), "Looks right".into())));
    }

    #[test]
    fn pill_never_repeats_or_lingers() {
        let mut l = Look { working: true, current: Some("Working".into()), ..Default::default() };
        l.caption("Working — done");
        assert_eq!(l.pill_text(false, true), Some(("Working".into(), "done".into())));
        // Idle with a stale caption: the pill closes.
        let mut idle = Look::default();
        idle.caption("Opened YouTube");
        assert_eq!(idle.pill_text(false, false), None);
        assert_eq!(idle.pill_text(false, true), Some(("Ottoman".into(), "Opened YouTube".into())));
        // An approval keeps its summary up however old it is.
        let ok = Look { approval: true, caption: "Pay $5".into(), ..Default::default() };
        assert_eq!(ok.pill_text(false, false), Some(("Needs your OK".into(), "Pay $5".into())));
    }

    /// Writes an open, listening pill to the PNG path in OTTOMAN_PILL_PNG, for a look.
    #[test]
    #[ignore]
    fn preview() {
        let text = ("Clicking".to_string(), "Send \u{2014} step 3".to_string());
        let l = Layout::new(pill_width(Some(text_width(&text, 1.0)), true), true);
        let mut f = frame(l, Some(&text));
        f.mic = true;
        f.level = 0.5;
        let s = draw(&f);
        let rgba: Vec<u8> = s.pixels().chunks(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
        let img = image::RgbaImage::from_raw(WIN_W as u32, WIN_H as u32, rgba).unwrap();
        let mut bg = image::RgbaImage::from_pixel(WIN_W as u32, WIN_H as u32, image::Rgba([120, 170, 230, 255]));
        image::imageops::overlay(&mut bg, &img, 0, 0);
        image::imageops::resize(&bg, WIN_W as u32 * 2, WIN_H as u32 * 2, image::imageops::FilterType::Triangle)
            .save(std::env::var("OTTOMAN_PILL_PNG").unwrap())
            .unwrap();
    }

    #[test]
    fn idle_pill_frame_key_is_stable() {
        let a = frame_key(OrbState::Idle, false, 0.0, MIN_W, 0.0, 1.0, None, (100, 0), 1.25);
        let b = frame_key(OrbState::Idle, false, 0.9, MIN_W, 0.0, 9.0, None, (100, 0), 1.25);
        assert!(a == b, "mic level and time do not dirty an idle closed pill");
        let c = frame_key(OrbState::Listening, true, 0.5, 300.0, 1.0, 1.0, Some(&("Listening".into(), String::new())), (100, 0), 1.25);
        assert!(a != c);
    }
}
